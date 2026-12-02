// SPDX-License-Identifier: GPL-3.0-or-later

//! The pending firmware condition changes, coalesced per slot so that the
//! queue can never overflow.
//!
//! For one firmware slot only two pending changes are ever meaningful: a Stop
//! for whatever the slot currently runs, followed by the Start or Update that
//! describes what it should run next. Anything else is redundant:
//!
//! | pending | incoming | pending afterwards |
//! |---|---|---|
//! | `[]` | Stop | `[Stop]` |
//! | `[Stop?, Start/Update]` | Stop | `[Stop]` (the earlier Stop is kept if there was one; a Start the firmware never received is dropped) |
//! | `[Stop?]` | Start | `[Stop?, Start]` |
//! | `[Stop?, Start(old)]` | Update | `[Stop?, Start(new)]` (the firmware has not started it yet, so it starts with the new parameters) |
//! | `[Stop?, Update(old)]` / `[]` | Update | `[Stop?, Update(new)]` |
//!
//! A Stop that was never preceded by a delivered Start is harmless: stopping
//! an idle firmware slot does nothing.
//!
//! Delivery order: every change has a position in one FIFO of at most two
//! entries per slot. A coalesced Start/Update keeps the position of the entry
//! it replaces; a Stop that supersedes a pending Start/Update takes a new
//! position at the back, so a Stop for a slot is always delivered before any
//! later Start for that slot, and changes for different slots keep the order
//! in which they were first queued. The FIFO is allocated once with room for
//! its maximum ([`ConditionQueue::CAPACITY`]) and never grows.

use crate::api::{ConditionChange, ConditionSlotChange};
use crate::engine::CONDITION_SLOT_COUNT;
use std::collections::VecDeque;

/// Position of one pending change in the delivery order.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum Token {
    Stop(u8),
    Next(u8),
}

/// What is pending for one firmware slot.
#[derive(Copy, Clone, Debug, Default)]
struct SlotPending {
    stop: Option<ConditionSlotChange>,
    /// A Start or Update.
    next: Option<ConditionSlotChange>,
}

/// Coalescing FIFO of firmware condition changes (see the module documentation).
#[derive(Clone, Debug)]
pub(crate) struct ConditionQueue {
    slots: [SlotPending; CONDITION_SLOT_COUNT],
    order: VecDeque<Token>,
}

impl Default for ConditionQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl ConditionQueue {
    /// Largest number of pending changes: one Stop and one Start/Update per slot.
    pub(crate) const CAPACITY: usize = 2 * CONDITION_SLOT_COUNT;

    pub(crate) fn new() -> Self {
        Self {
            slots: [SlotPending::default(); CONDITION_SLOT_COUNT],
            order: VecDeque::with_capacity(Self::CAPACITY),
        }
    }

    /// Number of pending changes, `0..=CAPACITY`.
    pub(crate) fn len(&self) -> usize {
        self.order.len()
    }

    /// Queues a change, coalescing it with what is pending for its slot.
    /// Never allocates. Changes for a slot outside `0..3` are ignored (the
    /// engine never produces them).
    pub(crate) fn push(&mut self, change: ConditionSlotChange) {
        let slot = change.slot;
        let Some(pending) = self.slots.get_mut(usize::from(slot)) else {
            debug_assert!(false, "condition slot {slot} out of range");
            return;
        };
        match change.change {
            ConditionChange::Stop => {
                if pending.next.take().is_some() {
                    self.order.retain(|token| *token != Token::Next(slot));
                }
                if pending.stop.is_none() {
                    pending.stop = Some(change);
                    self.order.push_back(Token::Stop(slot));
                }
            }
            ConditionChange::Start(parameters) | ConditionChange::Update(parameters) => {
                let unsent_start = pending
                    .next
                    .is_some_and(|next| matches!(next.change, ConditionChange::Start(_)));
                let change = if unsent_start {
                    ConditionSlotChange {
                        change: ConditionChange::Start(parameters),
                        ..change
                    }
                } else {
                    change
                };
                if pending.next.is_none() {
                    self.order.push_back(Token::Next(slot));
                }
                pending.next = Some(change);
            }
        }
        debug_assert!(self.order.len() <= Self::CAPACITY);
    }

    /// Removes the oldest pending change. Never allocates.
    pub(crate) fn pop(&mut self) -> Option<ConditionSlotChange> {
        loop {
            let token = self.order.pop_front()?;
            let change = match token {
                Token::Stop(slot) => self.slots[usize::from(slot)].stop.take(),
                Token::Next(slot) => self.slots[usize::from(slot)].next.take(),
            };
            if change.is_some() {
                return change;
            }
        }
    }

    /// Moves every pending change into `target`, oldest first, coalescing it there.
    pub(crate) fn move_into(&mut self, target: &mut ConditionQueue) {
        while let Some(change) = self.pop() {
            target.push(change);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_protocol::FirmwareSlotOperation::{self, Start, Stop, Update};
    use logicontrol_protocol::{ConditionKind, ConditionParameters};

    fn params(coefficient: i32) -> ConditionParameters {
        ConditionParameters {
            kind: ConditionKind::Spring,
            offset: 0,
            positive_coefficient: coefficient,
            negative_coefficient: coefficient,
            positive_saturation: 0,
            negative_saturation: 0,
            dead_band: 0,
        }
    }

    fn change(kind: FirmwareSlotOperation, slot: u8, handle: u32, c: i32) -> ConditionSlotChange {
        let change = match kind {
            Start => ConditionChange::Start(params(c)),
            Update => ConditionChange::Update(params(c)),
            Stop => ConditionChange::Stop,
        };
        ConditionSlotChange {
            change,
            slot,
            handle,
        }
    }

    fn drain(queue: &mut ConditionQueue) -> Vec<(FirmwareSlotOperation, u8, u32)> {
        std::iter::from_fn(|| queue.pop())
            .map(|c| (c.change.operation(), c.slot, c.handle))
            .collect()
    }

    #[test]
    fn distinct_slots_keep_fifo_order() {
        let mut queue = ConditionQueue::new();
        queue.push(change(Start, 2, 1, 0));
        queue.push(change(Start, 0, 2, 0));
        queue.push(change(Stop, 1, 3, 0));
        assert_eq!(
            drain(&mut queue),
            vec![(Start, 2, 1), (Start, 0, 2), (Stop, 1, 3)]
        );
    }

    #[test]
    fn stop_is_delivered_before_a_later_start_of_the_same_slot() {
        let mut queue = ConditionQueue::new();
        queue.push(change(Start, 1, 5, 0));
        queue.push(change(Start, 0, 1, 0));
        queue.push(change(Stop, 0, 1, 0));
        queue.push(change(Start, 0, 2, 0));
        // Slot 0: the undelivered Start(1) is superseded; Stop precedes Start(2).
        assert_eq!(
            drain(&mut queue),
            vec![(Start, 1, 5), (Stop, 0, 1), (Start, 0, 2)]
        );
    }

    #[test]
    fn update_merges_into_pending_start_with_new_parameters() {
        let mut queue = ConditionQueue::new();
        queue.push(change(Start, 0, 1, 10));
        queue.push(change(Start, 1, 2, 10));
        queue.push(change(Update, 0, 1, 20));
        queue.push(change(Update, 0, 1, 30));
        let first = queue.pop().unwrap();
        assert_eq!(
            (first.change, first.slot),
            (ConditionChange::Start(params(30)), 0)
        );
        assert_eq!(drain(&mut queue), vec![(Start, 1, 2)]);
    }

    #[test]
    fn updates_coalesce_to_the_latest() {
        let mut queue = ConditionQueue::new();
        for c in 0..100 {
            queue.push(change(Update, 2, 1, c));
        }
        assert_eq!(queue.len(), 1);
        assert_eq!(
            queue.pop().unwrap().change,
            ConditionChange::Update(params(99))
        );
    }

    #[test]
    fn repeated_stops_keep_the_first() {
        let mut queue = ConditionQueue::new();
        queue.push(change(Stop, 0, 1, 0));
        queue.push(change(Start, 0, 2, 0));
        queue.push(change(Stop, 0, 2, 0));
        assert_eq!(drain(&mut queue), vec![(Stop, 0, 1)]);
    }

    #[test]
    fn never_exceeds_capacity_and_never_grows() {
        let mut queue = ConditionQueue::new();
        let capacity = queue.order.capacity();
        let mut state = 0x1234_5678u32;
        for _ in 0..10_000 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let kind = [Start, Update, Stop][(state % 3) as usize];
            queue.push(change(kind, (state >> 8) as u8 % 3, state >> 16, 0));
            assert!(queue.len() <= ConditionQueue::CAPACITY);
            if state.is_multiple_of(7) {
                queue.pop();
            }
        }
        assert_eq!(queue.order.capacity(), capacity);
    }

    #[test]
    fn move_into_coalesces_in_the_target() {
        let mut source = ConditionQueue::new();
        let mut target = ConditionQueue::new();
        target.push(change(Stop, 0, 1, 0));
        source.push(change(Stop, 0, 2, 0));
        source.push(change(Stop, 1, 3, 0));
        source.move_into(&mut target);
        assert_eq!(source.len(), 0);
        assert_eq!(drain(&mut target), vec![(Stop, 0, 1), (Stop, 1, 3)]);
    }
}
