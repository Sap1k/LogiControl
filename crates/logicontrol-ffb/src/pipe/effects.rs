// SPDX-License-Identifier: GPL-3.0-or-later

//! The effect handles the game sees and their mapping to the broker's.

use logicontrol_protocol::validate::MAXIMUM_EFFECTS_PER_SESSION;
use std::num::NonZeroU32;

/// Issues the effect handles the game sees: 1, 2, 3, ... for the lifetime
/// of one backend (one COM object), never 0 and never repeated.
#[derive(Debug)]
pub(super) struct HandleAllocator {
    /// The next handle to issue; `None` once all `u32::MAX` handles are used.
    next: Option<NonZeroU32>,
}

impl HandleAllocator {
    pub(super) const fn new() -> Self {
        Self {
            next: Some(NonZeroU32::MIN),
        }
    }

    pub(super) fn is_exhausted(&self) -> bool {
        self.next.is_none()
    }

    pub(super) fn issue(&mut self) -> Option<NonZeroU32> {
        let handle = self.next?;
        self.next = handle.checked_add(1);
        Some(handle)
    }
}

/// The effects of one broker session: the game's handle and the broker's
/// handle for each, at most [`MAXIMUM_EFFECTS_PER_SESSION`] entries.
#[derive(Debug, Default)]
pub(super) struct EffectMap {
    entries: Vec<(NonZeroU32, u32)>,
}

impl EffectMap {
    pub(super) fn broker_handle(&self, game: u32) -> Option<u32> {
        self.entries
            .iter()
            .find(|(g, _)| g.get() == game)
            .map(|&(_, broker)| broker)
    }

    pub(super) fn is_full(&self) -> bool {
        self.entries.len() >= MAXIMUM_EFFECTS_PER_SESSION
    }

    /// Records a new effect. A broker handle already mapped (which a correct
    /// broker never returns twice) loses its old game handle, so one broker
    /// effect is never reachable through two game handles.
    pub(super) fn insert(&mut self, game: NonZeroU32, broker: u32) {
        self.entries.retain(|&(_, b)| b != broker);
        self.entries.push((game, broker));
    }

    /// Points `game` at `broker` (after an update answered with another handle).
    pub(super) fn remap(&mut self, game: u32, broker: u32) {
        self.entries
            .retain(|&(g, b)| g.get() == game || b != broker);
        if let Some(entry) = self.entries.iter_mut().find(|(g, _)| g.get() == game) {
            entry.1 = broker;
        }
    }

    pub(super) fn remove(&mut self, game: u32) {
        self.entries.retain(|&(g, _)| g.get() != game);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_handles_start_at_one_and_never_repeat() {
        let mut handles = HandleAllocator::new();
        assert_eq!(handles.issue().map(NonZeroU32::get), Some(1));
        assert_eq!(handles.issue().map(NonZeroU32::get), Some(2));
        handles.next = NonZeroU32::new(u32::MAX);
        assert_eq!(handles.issue().map(NonZeroU32::get), Some(u32::MAX));
        assert!(handles.is_exhausted());
        assert_eq!(handles.issue(), None, "no wrap to 0 or 1");
    }

    #[test]
    fn the_effect_map_is_bounded_and_one_to_one() {
        let game = |n| NonZeroU32::new(n).unwrap();
        let mut map = EffectMap::default();
        for n in 1..=MAXIMUM_EFFECTS_PER_SESSION as u32 {
            assert!(!map.is_full());
            map.insert(game(n), 100 + n);
        }
        assert!(map.is_full());
        assert_eq!(map.broker_handle(3), Some(103));
        map.remove(3);
        assert_eq!(map.broker_handle(3), None);
        assert!(!map.is_full());
        // A broker handle mapped twice keeps only the newest game handle.
        map.insert(game(40), 101);
        assert_eq!(map.broker_handle(1), None);
        assert_eq!(map.broker_handle(40), Some(101));
        map.remap(40, 102);
        assert_eq!(map.broker_handle(40), Some(102));
        assert_eq!(map.broker_handle(2), None);
        assert_eq!(map.broker_handle(0), None);
    }
}
