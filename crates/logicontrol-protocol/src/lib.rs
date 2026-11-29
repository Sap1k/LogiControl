// SPDX-License-Identifier: GPL-3.0-or-later

//! OS- and UI-independent LogiControl definitions.
//!
//! Frozen contract modules (written in Wave 0, extend-only afterwards):
//! - [`model`]: effect definitions, runtime settings, wheel and device enums.
//! - [`validate`]: trust-boundary validation shared by the provider DLL and the broker.
//! - [`ipc`]: IPC v2 constants, opcodes, result codes and error kinds, plus the
//!   frame, Hello, error-body and provider-message codecs in its submodules.
//! - [`control`] (feature `control`): JSON control-plane records.
//!
//! Modules added by the protocol work package:
//! - [`catalog`]: the four classic wheel definitions and [`catalog::try_identify`].
//! - [`encoder`]: [`ClassicWheelProtocol`], the Logitech report command encoders.
//! - [`effect_codec`]: the binary effect-definition encoding.
//! - [`provider_registry`]: the DirectInput provider's COM/registry data.
//!
//! Everything in this crate is deterministic and free of I/O.

#![forbid(unsafe_code)]

pub mod catalog;
pub mod effect_codec;
pub mod encoder;
pub mod ipc;
pub mod model;
pub mod provider_registry;
pub mod validate;
mod wire;

#[cfg(feature = "control")]
pub mod control;

pub use catalog::{WheelDefinition, WheelIdentity, try_identify};
pub use effect_codec::{EffectDecodeError, decode_effect, decode_validated_effect, encode_effect};
pub use encoder::{ClassicWheelProtocol, CommandSequence, FirmwareSlot, FirmwareSlotOperation};
pub use model::*;
