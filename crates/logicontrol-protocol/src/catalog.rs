// SPDX-License-Identifier: GPL-3.0-or-later
// Protocol behavior independently expressed from new-lg4ff, commit
// 2092db19f7b40854e0427a1b2e39eda9f8d0c3cd (GPL-2.0-or-later).

//! The classic Logitech wheel catalog.
//!
//! Ported from `ClassicWheelCatalog.cs`, `WheelDefinition.cs`,
//! `WheelProtocolProfile.cs`, `SteeringRangeDefinition.cs`,
//! `WheelIdentity.cs`, `WheelRevisionMatcher.cs` and `WheelCapabilities.cs`.
//!
//! A USB product ID describes the wheel's current *presentation mode*, not its
//! physical model. Several models share the `C294` compatibility presentation
//! (and `C298`/`C299`), so a model is only ever identified from the product ID
//! together with the USB `bcdDevice` revision (`HIDD_ATTRIBUTES.VersionNumber`).
//! An unknown revision yields no identity; callers must then treat the device
//! as read-only and send it no mode command.
//!
//! The catalog is compile-time data. The construction invariants the legacy
//! constructors enforced at run time are checked by [`WheelDefinition::validate`],
//! which runs in a `const` assertion over the built-in catalog, so a broken
//! catalog does not compile.

use crate::model::{HidReportLayout, LogitechCommand, WheelModel};
use std::fmt;

/// Logitech's USB vendor ID.
pub const LOGITECH_VENDOR_ID: u16 = 0x046D;

/// The Driving Force compatibility presentation that every classic wheel can
/// use at power-on. Never identify a model from this PID without a revision match.
pub const COMPATIBILITY_PRODUCT_ID: u16 = 0xC294;

/// Largest number of wheel candidates the broker tracks at once.
pub const MAXIMUM_CANDIDATES: usize = 8;

/// Identifies a model from the USB `bcdDevice`: matches when
/// `version & mask == expected`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct WheelRevisionMatcher {
    /// Bits of `bcdDevice` that identify the model.
    pub mask: u16,
    /// Required value of the masked bits.
    pub expected: u16,
}

impl WheelRevisionMatcher {
    /// Whether `version_number` (USB `bcdDevice`) belongs to this matcher.
    pub const fn matches(&self, version_number: u16) -> bool {
        version_number & self.mask == self.expected
    }
}

/// The USB presentation (mode) a wheel currently uses. Values match the legacy enum order.
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum UsbPresentationMode {
    /// `C294`: the power-on compatibility mode every classic wheel shares.
    DrivingForceCompatibility = 0,
    /// `C298`: Driving Force Pro mode (native for the Driving Force Pro).
    DrivingForcePro = 1,
    /// `C299`: G25 mode (native for the G25).
    G25 = 2,
    /// `C29A`: Driving Force GT native mode.
    DrivingForceGT = 3,
    /// `C29B`: G27 native mode.
    G27 = 4,
}

/// Force-feedback protocol family. Only the classic four-slot family exists today.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ForceFeedbackProtocolFamily {
    /// Four firmware slots (0 = constant force, 1..=3 conditions), seven-byte commands.
    LogitechClassicFourSlot,
}

/// How a wheel's steering range is set.
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum SteeringRangeStrategy {
    /// One `F8 81 lo hi` command with the range in degrees.
    ExtendedCommand81 = 0,
    /// The Driving Force Pro's two-command sequence; only 200 and 900 degrees.
    DrivingForceProDiscrete = 1,
}

/// How autocenter is configured.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum AutocenterStrategy {
    /// `F5` disable, `14` enable, `FE 0D` parameters.
    Classic,
}

/// One USB presentation a model can use.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct WheelPresentation {
    /// USB product ID of this presentation.
    pub product_id: u16,
    /// Which mode the product ID stands for.
    pub mode: UsbPresentationMode,
    /// Output report shape in this presentation.
    pub report_layout: HidReportLayout,
    /// True for exactly one presentation per model: the native mode the broker switches to.
    pub is_preferred: bool,
}

/// One command of a mode-switch plan, sent with `HidD_SetOutputReport`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ModeSwitchStep {
    /// The seven command bytes.
    pub command: LogitechCommand,
    /// Report ID that precedes the command in the output report.
    pub report_id: u8,
    /// Whether the wheel detaches from USB and re-enumerates after this step.
    /// Only the final step of a plan may expect a detach.
    pub detach_expected: bool,
}

/// The ordered commands that switch a wheel to its preferred presentation.
///
/// Invariant: at least one step; the last step expects a detach and no other does.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ModeSwitchPlan {
    /// Steps in send order.
    pub steps: &'static [ModeSwitchStep],
}

impl ModeSwitchPlan {
    /// Checks the plan invariant.
    pub const fn validate(&self) -> Result<(), CatalogError> {
        let count = self.steps.len();
        if count == 0 {
            return Err(CatalogError::EmptyModeSwitchPlan);
        }
        let mut index = 0;
        while index < count {
            let last = index + 1 == count;
            if self.steps[index].detach_expected != last {
                return Err(CatalogError::DetachNotOnlyOnFinalStep);
            }
            index += 1;
        }
        Ok(())
    }
}

/// Supported steering ranges in degrees.
///
/// Invariant: `0 < minimum_degrees <= maximum_degrees`. When `discrete_degrees`
/// is non-empty it is strictly increasing, within the bounds, and starts with
/// `minimum_degrees` and ends with `maximum_degrees`; only those values are
/// supported. Otherwise every value in `minimum_degrees..=maximum_degrees` is.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct SteeringRange {
    /// Smallest supported range, degrees lock to lock (> 0).
    pub minimum_degrees: i32,
    /// Largest supported range, degrees lock to lock.
    pub maximum_degrees: i32,
    /// When non-empty, the only supported ranges (strictly increasing).
    pub discrete_degrees: &'static [i32],
}

impl SteeringRange {
    /// Continuous 40..=900 degrees (Driving Force GT, G25, G27).
    pub const CONTINUOUS_40_900: Self = Self {
        minimum_degrees: 40,
        maximum_degrees: 900,
        discrete_degrees: &[],
    };

    /// Discrete {200, 900} degrees (Driving Force Pro).
    pub const DRIVING_FORCE_PRO: Self = Self {
        minimum_degrees: 200,
        maximum_degrees: 900,
        discrete_degrees: &[200, 900],
    };

    /// Whether only the listed discrete ranges are supported.
    pub const fn is_discrete(&self) -> bool {
        !self.discrete_degrees.is_empty()
    }

    /// Whether `degrees` can be set on this wheel.
    pub const fn supports(&self, degrees: i32) -> bool {
        if self.is_discrete() {
            let mut index = 0;
            while index < self.discrete_degrees.len() {
                if self.discrete_degrees[index] == degrees {
                    return true;
                }
                index += 1;
            }
            false
        } else {
            degrees >= self.minimum_degrees && degrees <= self.maximum_degrees
        }
    }

    /// Checks the range invariant.
    pub const fn validate(&self) -> Result<(), CatalogError> {
        if self.minimum_degrees <= 0 || self.maximum_degrees < self.minimum_degrees {
            return Err(CatalogError::InvalidSteeringBounds);
        }
        let values = self.discrete_degrees;
        if values.is_empty() {
            return Ok(());
        }
        if values[0] != self.minimum_degrees || values[values.len() - 1] != self.maximum_degrees {
            return Err(CatalogError::InvalidDiscreteRanges);
        }
        let mut index = 1;
        while index < values.len() {
            if values[index] <= values[index - 1] {
                return Err(CatalogError::InvalidDiscreteRanges);
            }
            index += 1;
        }
        Ok(())
    }
}

/// Feature flags of a wheel. Bit values match the legacy `[Flags]` enum.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default)]
pub struct WheelCapabilities(u32);

impl WheelCapabilities {
    /// No capability.
    pub const NONE: Self = Self(0);
    /// Can be switched to a native presentation.
    pub const NATIVE_MODE_SWITCH: Self = Self(1 << 0);
    /// The steering range can be set.
    pub const STEERING_RANGE: Self = Self(1 << 1);
    /// Has a configurable firmware autocenter spring.
    pub const AUTOCENTER: Self = Self(1 << 2);
    /// Has force feedback.
    pub const FORCE_FEEDBACK: Self = Self(1 << 3);
    /// Renders friction natively (otherwise it is sent as a damper).
    pub const NATIVE_FRICTION: Self = Self(1 << 4);

    /// The raw bit set.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Wraps raw bits, keeping unknown bits.
    pub const fn from_bits_retain(bits: u32) -> Self {
        Self(bits)
    }

    /// Whether every bit of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Bits set in either.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Bits of `self` not in `other`.
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl std::ops::BitOr for WheelCapabilities {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

impl fmt::Debug for WheelCapabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WheelCapabilities({:#04x})", self.0)
    }
}

/// How the encoders talk to a wheel. Model differences are expressed here,
/// never as model branches in the encoders.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct WheelProtocolProfile {
    /// Encoder family.
    pub family: ForceFeedbackProtocolFamily,
    /// How the range is set.
    pub steering_range: SteeringRangeStrategy,
    /// How autocenter is configured.
    pub autocenter: AutocenterStrategy,
    /// When false, friction is encoded as a damper.
    pub supports_native_friction: bool,
    /// Report layout in the preferred (native) presentation.
    pub native_report_layout: HidReportLayout,
}

/// Why a wheel definition violates a catalog invariant.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum CatalogError {
    /// The display name is empty or whitespace.
    EmptyDisplayName,
    /// No revision matcher.
    NoRevisionMatcher,
    /// No presentation.
    NoPresentation,
    /// Two presentations share a product ID.
    DuplicatePresentationProductId,
    /// A presentation's report layout cannot hold a command.
    InvalidReportLayout,
    /// Not exactly one presentation is preferred.
    PreferredPresentationCount,
    /// The protocol profile's layout differs from the preferred presentation's.
    NativeLayoutMismatch,
    /// The mode-switch plan has no step.
    EmptyModeSwitchPlan,
    /// A step other than the last expects a detach, or the last does not.
    DetachNotOnlyOnFinalStep,
    /// `minimum_degrees <= 0` or `maximum_degrees < minimum_degrees`.
    InvalidSteeringBounds,
    /// Discrete ranges are not strictly increasing from minimum to maximum.
    InvalidDiscreteRanges,
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::EmptyDisplayName => "the display name is empty",
            Self::NoRevisionMatcher => "at least one revision matcher is required",
            Self::NoPresentation => "at least one presentation is required",
            Self::DuplicatePresentationProductId => "presentation PIDs must be unique",
            Self::InvalidReportLayout => "the HID report layout is invalid",
            Self::PreferredPresentationCount => "exactly one preferred presentation is required",
            Self::NativeLayoutMismatch => {
                "the protocol and preferred presentation report layouts must match"
            }
            Self::EmptyModeSwitchPlan => "at least one mode-switch step is required",
            Self::DetachNotOnlyOnFinalStep => "only the final mode-switch step may expect detach",
            Self::InvalidSteeringBounds => "the steering range bounds are invalid",
            Self::InvalidDiscreteRanges => {
                "discrete steering ranges must be unique, bounded, and include both endpoints"
            }
        };
        f.write_str(text)
    }
}

impl std::error::Error for CatalogError {}

/// A physical wheel model and everything needed to drive it.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct WheelDefinition {
    /// The physical model.
    pub model: WheelModel,
    /// English product name shown in the UI.
    pub display_name: &'static str,
    /// The model matches when any matcher matches.
    pub revision_matchers: &'static [WheelRevisionMatcher],
    /// Every presentation the model can use; product IDs are unique.
    pub presentations: &'static [WheelPresentation],
    /// Commands that switch the wheel to its preferred presentation.
    pub preferred_mode_switch: ModeSwitchPlan,
    /// Supported steering ranges.
    pub steering_range: SteeringRange,
    /// Feature flags.
    pub capabilities: WheelCapabilities,
    /// How the encoders drive this model.
    pub protocol_profile: WheelProtocolProfile,
}

const fn layouts_equal(a: &HidReportLayout, b: &HidReportLayout) -> bool {
    a.output_report_len == b.output_report_len
        && a.report_id == b.report_id
        && a.command_payload_len == b.command_payload_len
}

impl WheelDefinition {
    /// Checks every invariant the legacy constructors enforced.
    pub const fn validate(&self) -> Result<(), CatalogError> {
        if self.display_name.trim_ascii().is_empty() {
            return Err(CatalogError::EmptyDisplayName);
        }
        if self.revision_matchers.is_empty() {
            return Err(CatalogError::NoRevisionMatcher);
        }
        let presentations = self.presentations;
        if presentations.is_empty() {
            return Err(CatalogError::NoPresentation);
        }
        let mut preferred_count = 0;
        let mut preferred_index = 0;
        let mut i = 0;
        while i < presentations.len() {
            if !presentations[i].report_layout.is_valid() {
                return Err(CatalogError::InvalidReportLayout);
            }
            let mut j = i + 1;
            while j < presentations.len() {
                if presentations[i].product_id == presentations[j].product_id {
                    return Err(CatalogError::DuplicatePresentationProductId);
                }
                j += 1;
            }
            if presentations[i].is_preferred {
                preferred_count += 1;
                preferred_index = i;
            }
            i += 1;
        }
        if preferred_count != 1 {
            return Err(CatalogError::PreferredPresentationCount);
        }
        if !layouts_equal(
            &self.protocol_profile.native_report_layout,
            &presentations[preferred_index].report_layout,
        ) {
            return Err(CatalogError::NativeLayoutMismatch);
        }
        if let Err(error) = self.preferred_mode_switch.validate() {
            return Err(error);
        }
        self.steering_range.validate()
    }

    /// The native presentation the broker switches the wheel to.
    ///
    /// Relies on the "exactly one preferred presentation" invariant; for a
    /// definition that violates it this returns the first presentation.
    pub fn preferred_presentation(&self) -> &'static WheelPresentation {
        self.presentations
            .iter()
            .find(|presentation| presentation.is_preferred)
            .unwrap_or(&self.presentations[0])
    }

    /// Product ID of the preferred presentation.
    pub fn preferred_product_id(&self) -> u16 {
        self.preferred_presentation().product_id
    }

    /// Smallest supported range in degrees.
    pub const fn minimum_range_degrees(&self) -> i32 {
        self.steering_range.minimum_degrees
    }

    /// Largest supported range in degrees.
    pub const fn maximum_range_degrees(&self) -> i32 {
        self.steering_range.maximum_degrees
    }

    /// Whether `version_number` (USB `bcdDevice`) belongs to this model.
    pub fn matches_revision(&self, version_number: u16) -> bool {
        self.revision_matchers
            .iter()
            .any(|matcher| matcher.matches(version_number))
    }

    /// The presentation with `product_id`, if this model can use it.
    pub fn presentation(&self, product_id: u16) -> Option<&'static WheelPresentation> {
        self.presentations
            .iter()
            .find(|presentation| presentation.product_id == product_id)
    }

    /// Whether this model can use `product_id`.
    pub fn can_present_as(&self, product_id: u16) -> bool {
        self.presentation(product_id).is_some()
    }
}

/// A physical model together with the presentation the device currently uses.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct WheelIdentity {
    /// The identified model.
    pub definition: &'static WheelDefinition,
    /// The presentation the device currently uses.
    pub presentation: &'static WheelPresentation,
    /// USB vendor ID (always Logitech for an identified wheel).
    pub vendor_id: u16,
    /// USB `bcdDevice`.
    pub version_number: u16,
}

impl WheelIdentity {
    /// The physical model.
    pub const fn model(&self) -> WheelModel {
        self.definition.model
    }

    /// The product ID the device currently presents.
    pub const fn presented_product_id(&self) -> u16 {
        self.presentation.product_id
    }

    /// Whether the device is already in its native presentation.
    pub const fn is_preferred_mode(&self) -> bool {
        self.presentation.is_preferred
    }
}

const CLASSIC_LAYOUT: HidReportLayout = HidReportLayout::CLASSIC_UNNUMBERED;

const COMMON_CAPABILITIES: WheelCapabilities = WheelCapabilities(
    WheelCapabilities::NATIVE_MODE_SWITCH.0
        | WheelCapabilities::STEERING_RANGE.0
        | WheelCapabilities::AUTOCENTER.0
        | WheelCapabilities::FORCE_FEEDBACK.0
        | WheelCapabilities::NATIVE_FRICTION.0,
);

const fn classic_profile(steering_range: SteeringRangeStrategy) -> WheelProtocolProfile {
    WheelProtocolProfile {
        family: ForceFeedbackProtocolFamily::LogitechClassicFourSlot,
        steering_range,
        autocenter: AutocenterStrategy::Classic,
        supports_native_friction: true,
        native_report_layout: CLASSIC_LAYOUT,
    }
}

const fn presentation(
    product_id: u16,
    mode: UsbPresentationMode,
    is_preferred: bool,
) -> WheelPresentation {
    WheelPresentation {
        product_id,
        mode,
        report_layout: CLASSIC_LAYOUT,
        is_preferred,
    }
}

const fn step(detach_expected: bool, command: [u8; LogitechCommand::LENGTH]) -> ModeSwitchStep {
    ModeSwitchStep {
        command: LogitechCommand(command),
        report_id: CLASSIC_LAYOUT.report_id,
        detach_expected,
    }
}

/// The built-in catalog. Ordering is significant for [`try_identify`]: first
/// match wins, the G27 precedes the broader G25 family, and the Driving Force
/// Pro is last.
pub static CATALOG: [WheelDefinition; 4] = [
    WheelDefinition {
        model: WheelModel::DrivingForceGT,
        display_name: "Driving Force GT",
        revision_matchers: &[WheelRevisionMatcher {
            mask: 0xFF00,
            expected: 0x1300,
        }],
        presentations: &[
            presentation(
                0xC294,
                UsbPresentationMode::DrivingForceCompatibility,
                false,
            ),
            presentation(0xC298, UsbPresentationMode::DrivingForcePro, false),
            presentation(0xC29A, UsbPresentationMode::DrivingForceGT, true),
        ],
        preferred_mode_switch: ModeSwitchPlan {
            steps: &[
                step(false, [0xF8, 0x0A, 0, 0, 0, 0, 0]),
                step(true, [0xF8, 0x09, 0x03, 0x01, 0, 0, 0]),
            ],
        },
        steering_range: SteeringRange::CONTINUOUS_40_900,
        capabilities: COMMON_CAPABILITIES,
        protocol_profile: classic_profile(SteeringRangeStrategy::ExtendedCommand81),
    },
    WheelDefinition {
        model: WheelModel::G27,
        display_name: "G27 Racing Wheel",
        revision_matchers: &[WheelRevisionMatcher {
            mask: 0xFFF0,
            expected: 0x1230,
        }],
        presentations: &[
            presentation(
                0xC294,
                UsbPresentationMode::DrivingForceCompatibility,
                false,
            ),
            presentation(0xC298, UsbPresentationMode::DrivingForcePro, false),
            presentation(0xC299, UsbPresentationMode::G25, false),
            presentation(0xC29B, UsbPresentationMode::G27, true),
        ],
        preferred_mode_switch: ModeSwitchPlan {
            steps: &[
                step(false, [0xF8, 0x0A, 0, 0, 0, 0, 0]),
                step(true, [0xF8, 0x09, 0x04, 0x01, 0, 0, 0]),
            ],
        },
        steering_range: SteeringRange::CONTINUOUS_40_900,
        capabilities: COMMON_CAPABILITIES,
        protocol_profile: classic_profile(SteeringRangeStrategy::ExtendedCommand81),
    },
    WheelDefinition {
        model: WheelModel::G25,
        display_name: "G25 Racing Wheel",
        revision_matchers: &[WheelRevisionMatcher {
            mask: 0xFF00,
            expected: 0x1200,
        }],
        presentations: &[
            presentation(
                0xC294,
                UsbPresentationMode::DrivingForceCompatibility,
                false,
            ),
            presentation(0xC298, UsbPresentationMode::DrivingForcePro, false),
            presentation(0xC299, UsbPresentationMode::G25, true),
        ],
        preferred_mode_switch: ModeSwitchPlan {
            steps: &[step(true, [0xF8, 0x10, 0, 0, 0, 0, 0])],
        },
        steering_range: SteeringRange::CONTINUOUS_40_900,
        capabilities: COMMON_CAPABILITIES,
        protocol_profile: classic_profile(SteeringRangeStrategy::ExtendedCommand81),
    },
    WheelDefinition {
        model: WheelModel::DrivingForcePro,
        display_name: "Driving Force Pro",
        revision_matchers: &[WheelRevisionMatcher {
            mask: 0xF000,
            expected: 0x1000,
        }],
        presentations: &[
            presentation(
                0xC294,
                UsbPresentationMode::DrivingForceCompatibility,
                false,
            ),
            presentation(0xC298, UsbPresentationMode::DrivingForcePro, true),
        ],
        preferred_mode_switch: ModeSwitchPlan {
            steps: &[step(true, [0xF8, 0x01, 0, 0, 0, 0, 0])],
        },
        steering_range: SteeringRange::DRIVING_FORCE_PRO,
        capabilities: COMMON_CAPABILITIES,
        protocol_profile: classic_profile(SteeringRangeStrategy::DrivingForceProDiscrete),
    },
];

// The built-in catalog must satisfy every invariant; a violation fails the build.
const _: () = {
    let mut index = 0;
    while index < CATALOG.len() {
        if CATALOG[index].validate().is_err() {
            panic!("the built-in wheel catalog violates an invariant");
        }
        index += 1;
    }
};

/// Every built-in definition, in identification order.
pub fn all() -> &'static [WheelDefinition] {
    &CATALOG
}

/// The built-in definition of `model`. Every [`WheelModel`] has one.
pub fn definition(model: WheelModel) -> &'static WheelDefinition {
    match model {
        WheelModel::DrivingForceGT => &CATALOG[0],
        WheelModel::G27 => &CATALOG[1],
        WheelModel::G25 => &CATALOG[2],
        WheelModel::DrivingForcePro => &CATALOG[3],
    }
}

/// Identifies a physical model from its USB identity.
///
/// Returns `None` for a non-Logitech vendor, an unknown product ID, or a
/// revision that no definition matches. The first definition (in
/// [`CATALOG`] order) whose revision matcher matches *and* that can present
/// as `product_id` wins. A product ID alone never identifies a model, which is
/// what keeps unknown `C294` revisions read-only.
pub fn try_identify(vendor_id: u16, product_id: u16, version_number: u16) -> Option<WheelIdentity> {
    if vendor_id != LOGITECH_VENDOR_ID {
        return None;
    }
    CATALOG.iter().find_map(|definition| {
        if !definition.matches_revision(version_number) {
            return None;
        }
        definition
            .presentation(product_id)
            .map(|presentation| WheelIdentity {
                definition,
                presentation,
                vendor_id,
                version_number,
            })
    })
}

/// Why a tuning cannot be applied to a wheel (feature `control`).
#[cfg(feature = "control")]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum TuningValidationError {
    /// The wheel cannot be set to this range.
    RangeUnsupported {
        /// Display name of the wheel.
        display_name: &'static str,
        /// The rejected range.
        degrees: i32,
    },
    /// A percentage is outside `0..=100`.
    PercentOutOfRange,
}

#[cfg(feature = "control")]
impl TuningValidationError {
    /// The matching IPC error kind.
    pub const fn error_kind(&self) -> crate::ipc::ErrorKind {
        match self {
            Self::RangeUnsupported { .. } => crate::ipc::ErrorKind::RangeUnsupported,
            Self::PercentOutOfRange => crate::ipc::ErrorKind::PercentOutOfRange,
        }
    }
}

#[cfg(feature = "control")]
impl fmt::Display for TuningValidationError {
    /// Same English text as the legacy `WheelTuningSettings.TryValidate`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RangeUnsupported {
                display_name,
                degrees,
            } => write!(
                f,
                "{display_name} does not support a {degrees}-degree range."
            ),
            Self::PercentOutOfRange => {
                f.write_str("Force-feedback percentages must be between 0 and 100.")
            }
        }
    }
}

#[cfg(feature = "control")]
impl std::error::Error for TuningValidationError {}

/// Checks a tuning against a wheel exactly as the legacy
/// `WheelTuningSettings.TryValidate` did: the range first, then the percentages.
#[cfg(feature = "control")]
pub fn validate_tuning(
    tuning: &crate::control::WheelTuningSettings,
    definition: &WheelDefinition,
) -> Result<(), TuningValidationError> {
    if !definition.steering_range.supports(tuning.range_degrees) {
        return Err(TuningValidationError::RangeUnsupported {
            display_name: definition.display_name,
            degrees: tuning.range_degrees,
        });
    }
    if !tuning.percentages_valid() {
        return Err(TuningValidationError::PercentOutOfRange);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_catalog_is_valid_and_ordered() {
        let models: Vec<_> = all().iter().map(|d| d.model).collect();
        assert_eq!(
            models,
            [
                WheelModel::DrivingForceGT,
                WheelModel::G27,
                WheelModel::G25,
                WheelModel::DrivingForcePro
            ]
        );
        for model in WheelModel::ALL {
            assert_eq!(definition(model).model, model);
            assert_eq!(definition(model).validate(), Ok(()));
        }
    }

    #[test]
    fn invalid_plans_and_ranges_are_rejected() {
        static NO_DETACH: [ModeSwitchStep; 1] = [ModeSwitchStep {
            command: LogitechCommand([0; 7]),
            report_id: 0,
            detach_expected: false,
        }];
        static EARLY_DETACH: [ModeSwitchStep; 2] = [
            ModeSwitchStep {
                command: LogitechCommand([0; 7]),
                report_id: 0,
                detach_expected: true,
            },
            ModeSwitchStep {
                command: LogitechCommand([0; 7]),
                report_id: 0,
                detach_expected: true,
            },
        ];
        assert_eq!(
            ModeSwitchPlan { steps: &[] }.validate(),
            Err(CatalogError::EmptyModeSwitchPlan)
        );
        assert_eq!(
            ModeSwitchPlan { steps: &NO_DETACH }.validate(),
            Err(CatalogError::DetachNotOnlyOnFinalStep)
        );
        assert_eq!(
            ModeSwitchPlan {
                steps: &EARLY_DETACH
            }
            .validate(),
            Err(CatalogError::DetachNotOnlyOnFinalStep)
        );

        let bad = |min, max, discrete: &'static [i32]| SteeringRange {
            minimum_degrees: min,
            maximum_degrees: max,
            discrete_degrees: discrete,
        };
        assert_eq!(
            bad(0, 900, &[]).validate(),
            Err(CatalogError::InvalidSteeringBounds)
        );
        assert_eq!(
            bad(900, 200, &[]).validate(),
            Err(CatalogError::InvalidSteeringBounds)
        );
        assert_eq!(
            bad(200, 900, &[200, 540]).validate(),
            Err(CatalogError::InvalidDiscreteRanges)
        );
        assert_eq!(
            bad(200, 900, &[200, 200, 900]).validate(),
            Err(CatalogError::InvalidDiscreteRanges)
        );
        assert_eq!(
            bad(200, 900, &[200, 1000, 900]).validate(),
            Err(CatalogError::InvalidDiscreteRanges)
        );
    }

    #[test]
    fn invalid_definitions_are_rejected() {
        let base = *definition(WheelModel::DrivingForceGT);
        let check = |mutate: &dyn Fn(&mut WheelDefinition), expected| {
            let mut copy = base;
            mutate(&mut copy);
            assert_eq!(copy.validate(), Err(expected));
        };
        check(&|d| d.display_name = "  ", CatalogError::EmptyDisplayName);
        check(
            &|d| d.revision_matchers = &[],
            CatalogError::NoRevisionMatcher,
        );
        check(&|d| d.presentations = &[], CatalogError::NoPresentation);
        static DUPLICATE: [WheelPresentation; 2] = [
            presentation(
                0xC294,
                UsbPresentationMode::DrivingForceCompatibility,
                false,
            ),
            presentation(0xC294, UsbPresentationMode::DrivingForceGT, true),
        ];
        check(
            &|d| d.presentations = &DUPLICATE,
            CatalogError::DuplicatePresentationProductId,
        );
        static NONE_PREFERRED: [WheelPresentation; 1] = [presentation(
            0xC294,
            UsbPresentationMode::DrivingForceCompatibility,
            false,
        )];
        check(
            &|d| d.presentations = &NONE_PREFERRED,
            CatalogError::PreferredPresentationCount,
        );
        static TWO_PREFERRED: [WheelPresentation; 2] = [
            presentation(0xC294, UsbPresentationMode::DrivingForceCompatibility, true),
            presentation(0xC29A, UsbPresentationMode::DrivingForceGT, true),
        ];
        check(
            &|d| d.presentations = &TWO_PREFERRED,
            CatalogError::PreferredPresentationCount,
        );
        static BAD_LAYOUT: [WheelPresentation; 1] = [WheelPresentation {
            product_id: 0xC29A,
            mode: UsbPresentationMode::DrivingForceGT,
            report_layout: HidReportLayout {
                output_report_len: 7,
                report_id: 0,
                command_payload_len: 7,
            },
            is_preferred: true,
        }];
        check(
            &|d| d.presentations = &BAD_LAYOUT,
            CatalogError::InvalidReportLayout,
        );
        check(
            &|d| {
                d.protocol_profile.native_report_layout = HidReportLayout {
                    output_report_len: 9,
                    report_id: 1,
                    command_payload_len: 7,
                }
            },
            CatalogError::NativeLayoutMismatch,
        );
    }
}
