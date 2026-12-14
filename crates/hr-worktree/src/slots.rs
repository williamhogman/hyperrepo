//! The slot table.
//!
//! Slots are fixed mount paths of one length, reused after removal
//! (architecture, section 4.4). The table is not a file: a slot is a
//! field of the record that holds it, and the table is rebuilt from the
//! records of the attached volumes at agent start. Two facts must agree
//! with it and are checked by attach and by `hr doctor`:
//!
//! - a slot named by a live record is free of any overlay of an earlier
//!   snapfs session before it is mounted;
//! - a slot that carries an overlay belongs to exactly one live record.
//!
//! Allocation takes the lowest free slot, so that a small number of slot
//! paths is reused and path-keyed tool state stays warm.

use hr_common::{Slot, WorktreeId};

/// Which worktree holds which slot. In memory, owned by the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotTable {
    holders: Vec<Option<WorktreeId>>,
}

impl SlotTable {
    /// A table with every slot free except [`Slot::TEMPLATE`], which is
    /// reserved for baking index templates.
    #[must_use]
    pub fn new() -> SlotTable {
        SlotTable { holders: vec![None; usize::from(Slot::COUNT)] }
    }

    /// Claim the lowest free slot for a worktree. `None` when all are in
    /// use.
    pub fn claim(&mut self, worktree: WorktreeId) -> Option<Slot> {
        let free = self.holders.iter().enumerate().position(|(number, holder)| {
            holder.is_none() && number != usize::from(Slot::TEMPLATE.number())
        })?;
        self.holders[free] = Some(worktree);
        Slot::new(u16::try_from(free).ok()?)
    }

    /// Record that a worktree holds a slot, as its record says. Returns
    /// the other worktree when the slot is already held. `Lifecycle::load`
    /// adopts the slots of records that are not `removing` first and
    /// those of `removing` records only when the mount table shows their
    /// overlay still there, so a slot named by a live record and by a
    /// record under removal is not a conflict. Two records that are not
    /// `removing` naming one slot is damage that attach reports and
    /// refuses.
    pub fn adopt(&mut self, slot: Slot, worktree: WorktreeId) -> Result<(), WorktreeId> {
        match self.holders[usize::from(slot.number())] {
            Some(other) if other != worktree => Err(other),
            _ => {
                self.holders[usize::from(slot.number())] = Some(worktree);
                Ok(())
            }
        }
    }

    /// Free a slot, if this worktree holds it.
    pub fn release(&mut self, slot: Slot, worktree: WorktreeId) {
        let holder = &mut self.holders[usize::from(slot.number())];
        if *holder == Some(worktree) {
            *holder = None;
        }
    }

    /// The worktree that holds a slot.
    #[must_use]
    pub fn holder(&self, slot: Slot) -> Option<WorktreeId> {
        self.holders[usize::from(slot.number())]
    }

    /// Number of slots in use.
    #[must_use]
    pub fn in_use(&self) -> usize {
        self.holders.iter().flatten().count()
    }
}

impl Default for SlotTable {
    fn default() -> SlotTable {
        SlotTable::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> WorktreeId {
        WorktreeId::from_bytes([n; 16])
    }

    #[test]
    fn the_lowest_free_slot_is_reused() {
        let mut table = SlotTable::new();
        assert_eq!(table.claim(id(1)).unwrap().number(), 0);
        assert_eq!(table.claim(id(2)).unwrap().number(), 1);
        table.release(Slot::new(0).unwrap(), id(2));
        assert_eq!(table.holder(Slot::new(0).unwrap()), Some(id(1)));
        table.release(Slot::new(0).unwrap(), id(1));
        assert_eq!(table.claim(id(3)).unwrap().number(), 0);
        assert_eq!(table.in_use(), 2);
    }

    #[test]
    fn the_template_slot_is_never_handed_out_and_a_full_table_says_so() {
        let mut table = SlotTable::new();
        let mut claimed = 0u16;
        while let Some(slot) = table.claim(id(9)) {
            assert_ne!(slot, Slot::TEMPLATE);
            claimed += 1;
        }
        assert_eq!(claimed, Slot::COUNT - 1);
    }

    #[test]
    fn two_records_for_one_slot_are_reported() {
        let mut table = SlotTable::new();
        let slot = Slot::new(5).unwrap();
        table.adopt(slot, id(1)).unwrap();
        table.adopt(slot, id(1)).unwrap();
        assert_eq!(table.adopt(slot, id(2)), Err(id(1)));
    }
}
