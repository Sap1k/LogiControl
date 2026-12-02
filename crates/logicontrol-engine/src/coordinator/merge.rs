// SPDX-License-Identifier: GPL-3.0-or-later

//! Partial effect updates: merging the masked fields of an update into the
//! stored definition.

use crate::engine::EffectEngine;
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::validate::validate_effect;
use logicontrol_protocol::{EffectCommon, EffectDefinition, EffectUpdateMask};

/// The definition an upsert of `definition` with `mask` stores: a new effect
/// (`handle == 0`, which requires `mask == ALL`) or the merge into the stored
/// one. Errors: `InvalidArgument`, `NotFound`.
pub(super) fn effective_definition(
    engine: &EffectEngine,
    handle: u32,
    mask: EffectUpdateMask,
    definition: &EffectDefinition,
) -> Result<EffectDefinition, ResultCode> {
    if handle == 0 {
        if mask != EffectUpdateMask::ALL {
            return Err(ResultCode::InvalidArgument);
        }
        return Ok(definition.clone());
    }

    let existing = engine.definition(handle).ok_or(ResultCode::NotFound)?;
    merge(existing, definition, mask).ok_or(ResultCode::InvalidArgument)
}

/// Merges the masked fields of `update` into `existing` (legacy `TryMerge`).
///
/// Returns `None` when the kinds differ, the axis would change, or the merged
/// definition is invalid.
pub fn merge(
    existing: &EffectDefinition,
    update: &EffectDefinition,
    mask: EffectUpdateMask,
) -> Option<EffectDefinition> {
    if existing.kind() != update.kind() {
        return None;
    }

    // The definition each field is taken from.
    let source = |bit: EffectUpdateMask| {
        if mask.contains(bit) { update } else { existing }
    };
    let axis = source(EffectUpdateMask::AXIS).common.axis;
    if axis != existing.common.axis {
        return None;
    }

    let common = EffectCommon {
        duration_us: source(EffectUpdateMask::DURATION).common.duration_us,
        start_delay_us: source(EffectUpdateMask::START_DELAY).common.start_delay_us,
        sample_period_us: source(EffectUpdateMask::SAMPLE_PERIOD)
            .common
            .sample_period_us,
        gain: source(EffectUpdateMask::GAIN).common.gain,
        direction: source(EffectUpdateMask::DIRECTION).common.direction,
        envelope: source(EffectUpdateMask::ENVELOPE).common.envelope,
        axis,
    };
    let parameters = source(EffectUpdateMask::TYPE_SPECIFIC).parameters.clone();
    let merged = EffectDefinition { common, parameters };
    validate_effect(&merged).ok()?;
    Some(merged)
}
