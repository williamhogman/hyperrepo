//! Properties of the record codec and the slot table
//! (R-TEST-PROPERTIES-OVER-EXAMPLES), from a fixed seed.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;

use hr_common::{Epoch, Slot, Stamp, Tier, View, WorktreeId, WorktreeState};
use hr_core::Oid;
use hr_worktree::{Record, SlotTable};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed};

/// A fixed seed, and no regression files beside the sources: a failing
/// case is shrunk, printed, and added as an example by hand.
fn config() -> Config {
    let base = Config::default();
    let rng_seed = if base.rng_seed == RngSeed::Random {
        RngSeed::Fixed(0x6872_2d77_6f72_6b74)
    } else {
        base.rng_seed
    };
    Config { rng_seed, failure_persistence: None, ..base }
}

fn state() -> impl Strategy<Value = WorktreeState> {
    prop_oneof![
        Just(WorktreeState::Creating),
        Just(WorktreeState::Live),
        Just(WorktreeState::Parked),
        Just(WorktreeState::Condemned),
        Just(WorktreeState::Removing),
    ]
}

fn record() -> impl Strategy<Value = Record> {
    let ids = (any::<[u8; 16]>(), "[A-Za-z0-9._-]{1,64}", state(), any::<bool>());
    let place = (proptest::option::of(0u16..1000), any::<(u32, u32, u32)>(), any::<[u8; 20]>());
    let times = (any::<[u8; 20]>(), any::<u64>(), any::<u64>(), any::<u64>(), 1u64.., 1u64..);
    let flags = (any::<(bool, bool, bool, bool)>(), proptest::option::of("/[a-z/ \u{e9}]{1,80}"));
    (ids, place, times, flags).prop_map(|(ids, place, times, flags)| {
        let (id, name, state, rootless) = ids;
        let (slot, (contract, uid, gid), base) = place;
        let (root_tree, epoch, stamp, created_unix_ms, guard, attach) = times;
        let ((guarded, attached, forced, deleting), link) = flags;
        Record {
            id: WorktreeId::from_bytes(id),
            name,
            state,
            tier: if rootless { Tier::Rootless } else { Tier::Privileged },
            slot: slot.and_then(Slot::new),
            view: View { contract, uid, gid },
            base: Oid::from_bytes(base),
            root_tree: Oid::from_bytes(root_tree),
            creation_epoch: Epoch(epoch),
            creation_stamp: Stamp::from_raw(stamp),
            created_unix_ms,
            guard_stamp: guarded.then(|| Stamp::from_raw(guard)),
            attach_stamp: attached.then(|| Stamp::from_raw(attach)),
            forced,
            deleting,
            link: link.map(Into::into),
        }
    })
}

/// One step of a slot table's life.
#[derive(Debug, Clone)]
enum Step {
    Claim(u8),
    Release(u16, u8),
    Adopt(u16, u8),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        any::<u8>().prop_map(Step::Claim),
        (0u16..12, any::<u8>()).prop_map(|(slot, id)| Step::Release(slot, id)),
        (0u16..12, any::<u8>()).prop_map(|(slot, id)| Step::Adopt(slot, id)),
    ]
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn a_record_decodes_to_what_was_encoded(record in record()) {
        let bytes = record.encode();
        prop_assert_eq!(Record::decode(&bytes).unwrap(), record);
    }

    #[test]
    fn a_damaged_record_is_never_another_record(record in record(), at in any::<prop::sample::Index>(), bit in 0u8..8) {
        let mut bytes = record.encode();
        let at = at.index(bytes.len());
        bytes[at] ^= 1 << bit;
        prop_assert!(Record::decode(&bytes).is_err());
        prop_assert!(Record::decode(&bytes[..at]).is_err());
    }

    #[test]
    fn the_slot_table_agrees_with_a_map(steps in proptest::collection::vec(step(), 0..200)) {
        let id = |byte: u8| WorktreeId::from_bytes([byte; 16]);
        let mut table = SlotTable::new();
        let mut model: BTreeMap<u16, u8> = BTreeMap::new();
        for step in steps {
            match step {
                Step::Claim(owner) => {
                    // The lowest free slot, never the template's.
                    let lowest = (0..Slot::COUNT)
                        .find(|slot| !model.contains_key(slot) && *slot != Slot::TEMPLATE.number());
                    let claimed = table.claim(id(owner)).map(Slot::number);
                    prop_assert_eq!(claimed, lowest);
                    if let Some(slot) = lowest {
                        model.insert(slot, owner);
                    }
                }
                Step::Release(slot, owner) => {
                    table.release(Slot::new(slot).unwrap(), id(owner));
                    if model.get(&slot) == Some(&owner) {
                        model.remove(&slot);
                    }
                }
                Step::Adopt(slot, owner) => {
                    let adopted = table.adopt(Slot::new(slot).unwrap(), id(owner));
                    match model.get(&slot) {
                        Some(holder) if *holder != owner => prop_assert_eq!(adopted, Err(id(*holder))),
                        _ => {
                            prop_assert_eq!(adopted, Ok(()));
                            model.insert(slot, owner);
                        }
                    }
                }
            }
            prop_assert_eq!(table.in_use(), model.len());
            for (slot, owner) in &model {
                prop_assert_eq!(table.holder(Slot::new(*slot).unwrap()), Some(id(*owner)));
            }
        }
    }
}
