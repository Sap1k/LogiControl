// SPDX-License-Identifier: GPL-3.0-or-later

//! Wrapping arithmetic on the microsecond timeline.
//!
//! [`Micros`]' operators saturate. The effect timeline, the leases and the
//! range-lock staleness keep the legacy implementation's unchecked (wrapping)
//! `long` arithmetic instead, so that their results stay identical for every
//! input the legacy traces and the randomized tests feed them, including
//! times near the `i64` bounds.

use logicontrol_common::Micros;

/// Wrapping `+` and `-` for [`Micros`].
pub(crate) trait WrappingMicros {
    /// `self + span`, wrapping at the `i64` bounds.
    fn wrapping_add(self, span: Micros) -> Micros;
    /// `self - earlier`, wrapping at the `i64` bounds.
    fn wrapping_sub(self, earlier: Micros) -> Micros;
}

impl WrappingMicros for Micros {
    fn wrapping_add(self, span: Micros) -> Micros {
        Micros(self.as_micros().wrapping_add(span.as_micros()))
    }

    fn wrapping_sub(self, earlier: Micros) -> Micros {
        Micros(self.as_micros().wrapping_sub(earlier.as_micros()))
    }
}
