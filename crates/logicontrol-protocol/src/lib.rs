// SPDX-License-Identifier: GPL-3.0-or-later

//! OS- and UI-independent LogiControl definitions.
//!
//! - [`model`]: effect definitions, runtime settings, wheel and device enums.
//! - [`validate`]: trust-boundary validation shared by the provider DLL and the broker.
//! - [`catalog`]: the four classic wheel definitions and [`catalog::try_identify`].
//! - [`encoder`]: [`ClassicWheelProtocol`], the Logitech report command encoders.
//! - [`effect_codec`]: the binary effect-definition encoding.
//! - [`lifecycle`]: [`LifecycleReason`], why the device lifecycle is in its state.
//! - [`ipc`]: IPC v2 constants, opcodes, result codes and error kinds, plus the
//!   frame, Hello, error-body and provider-message codecs in its submodules.
//! - [`provider_registry`]: the DirectInput provider's COM/registry data.
//! - [`control`] (feature `control`): the JSON control-plane records and the
//!   typed control-pipe requests.
//!
//! Everything in this crate is deterministic and free of I/O. Without the
//! `control` feature it has no serde dependency, which is how the provider DLL
//! uses it.

#![forbid(unsafe_code)]

pub mod catalog;
pub mod effect_codec;
pub mod encoder;
pub mod ipc;
pub mod lifecycle;
pub mod model;
pub mod provider_registry;
pub mod validate;
mod wire;

#[cfg(feature = "control")]
pub mod control;
#[cfg(feature = "control")]
pub mod profile_rules;

pub use catalog::{WheelDefinition, WheelIdentity, try_identify};
pub use effect_codec::{EffectDecodeError, decode_effect, decode_validated_effect, encode_effect};
pub use encoder::{ClassicWheelProtocol, CommandSequence, FirmwareSlot, FirmwareSlotOperation};
pub use lifecycle::{CorrelationMethod, FailureCause, LifecycleReason};
pub use model::{
    ConditionKind, ConditionParameters, DeviceLifecycleState, EffectCommon, EffectDefinition,
    EffectEnvelope, EffectParameters, EffectPlaybackState, EffectUpdateMask, ForceEffectKind,
    ForceTestDirection, HidReportLayout, LogitechCommand, NOMINAL_MAX, ProviderDeviceCommand,
    ProviderDeviceState, RuntimeSettings, Waveform, WheelIdentityStatus, WheelModel,
};
