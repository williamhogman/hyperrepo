//! Property tests: both stores against in-memory models.
//!
//! A case is a random sequence of batches, reopens and compactions. After
//! every step the store must hold exactly what the model holds: every
//! record and blob byte for byte, every lookup as a linear scan of the
//! model answers it, and a typed "missing" for ids the model lacks.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::{BTreeMap, BTreeSet};

use hr_core::{ContentId, Oid, Sha256};
use hr_store::{BlobStore, CompactOptions, TreeStore};
use proptest::prelude::*;

use common::{
    TempDir, Tree, any_blob, any_tree, assert_blob_missing, assert_blobs_match,
    assert_tree_missing, assert_trees_match, config, content_id,
};

#[derive(Debug, Clone)]
enum TreeOp {
    /// One batch. The flag picks `add_entries` over `add` for odd items.
    Insert(Vec<Tree>, bool),
    Reopen,
    CompactAll,
    CompactTiered,
}

fn tree_op() -> impl Strategy<Value = TreeOp> {
    prop_oneof![
        5 => (proptest::collection::vec(any_tree(6), 0..6), any::<bool>())
            .prop_map(|(trees, by_entries)| TreeOp::Insert(trees, by_entries)),
        2 => Just(TreeOp::Reopen),
        1 => Just(TreeOp::CompactAll),
        2 => Just(TreeOp::CompactTiered),
    ]
}

/// Oids that no generated tree has: a tree's oid is a SHA-1 of its
/// entries, and these are fixed patterns.
fn absent_oids() -> [Oid; 3] {
    [Oid::ZERO, Oid::from_bytes([0xff; 20]), Oid::from_bytes([0x5a; 20])]
}

proptest! {
    #![proptest_config(config(40))]

    #[test]
    fn tree_store_matches_its_model(ops in proptest::collection::vec(tree_op(), 1..12)) {
        let dir = TempDir::new("tree-model");
        let mut store = TreeStore::open(dir.path()).unwrap();
        let mut model: BTreeMap<Oid, Tree> = BTreeMap::new();
        for op in ops {
            match op {
                TreeOp::Insert(trees, by_entries) => {
                    let mut batch = store.batch().unwrap();
                    let (mut new, mut duplicates) = (0u64, 0u64);
                    for (i, tree) in trees.iter().enumerate() {
                        let added = if by_entries && i % 2 == 1 {
                            let entries = tree.entries.iter().map(hr_core::TreeEntry::as_ref);
                            batch.add_entries(&tree.oid, entries).unwrap()
                        } else {
                            batch.add(&tree.record()).unwrap()
                        };
                        let known = model.contains_key(&tree.oid);
                        prop_assert_eq!(added, !known);
                        if known { duplicates += 1 } else { new += 1 }
                        model.insert(tree.oid, tree.clone());
                    }
                    prop_assert_eq!(batch.len() as u64, new);
                    let before = store.stats();
                    let report = batch.commit().unwrap();
                    prop_assert_eq!(report.records, new);
                    prop_assert_eq!(report.duplicates, duplicates);
                    prop_assert_eq!(report.run.is_some(), new > 0);
                    // A batch with nothing new writes no file.
                    prop_assert_eq!(store.stats().runs, before.runs + usize::from(new > 0));
                }
                TreeOp::Reopen => {
                    drop(store);
                    store = TreeStore::open(dir.path()).unwrap();
                    prop_assert!(store.recovery().is_clean(), "{:?}", store.recovery());
                }
                TreeOp::CompactAll => {
                    let before = store.stats();
                    let report = store.compact_all().unwrap();
                    let after = store.stats();
                    prop_assert!(after.runs <= 1);
                    prop_assert_eq!(after.records, model.len() as u64);
                    prop_assert_eq!(report.merged_runs, if before.runs >= 2 { before.runs } else { 0 });
                }
                TreeOp::CompactTiered => {
                    let before = store.stats();
                    let report = store.compact_tiered().unwrap();
                    let after = store.stats();
                    prop_assert!(after.runs <= before.runs);
                    prop_assert!(after.records <= before.records);
                    if report.merged_runs > 0 {
                        prop_assert_eq!(after.runs, before.runs - report.merged_runs + 1);
                        // Nothing left to do: a second call is a no-op.
                        prop_assert_eq!(store.compact_tiered().unwrap().merged_runs, 0);
                    }
                }
            }
            let snapshot = store.snapshot();
            assert_trees_match(&snapshot, &model);
            for oid in absent_oids() {
                assert_tree_missing(&snapshot, &oid);
            }
            prop_assert!(snapshot.stats().records >= model.len() as u64);
            prop_assert_eq!(snapshot.verify().unwrap(), snapshot.stats().records);
        }
        // Whatever the history, a read-only open beside the writer agrees.
        let reader = TreeStore::open_read_only(dir.path()).unwrap();
        assert_trees_match(&reader.snapshot(), &model);
    }
}

#[derive(Debug, Clone)]
enum BlobOp {
    /// One batch of content, hashed and compressed by the store.
    Insert(Vec<(Vec<u8>, bool)>),
    /// One batch of frames exported from another store: the wire path.
    InsertFrames(Vec<(Vec<u8>, bool)>),
    Reopen,
    /// Full compaction with the given thresholds.
    Compact(u64, u64),
    /// Tiered compaction with the given thresholds.
    CompactTiered(u64, u64),
}

fn blob_op() -> impl Strategy<Value = BlobOp> {
    let blobs = || proptest::collection::vec(any_blob(), 0..6);
    prop_oneof![
        4 => blobs().prop_map(BlobOp::Insert),
        2 => blobs().prop_map(BlobOp::InsertFrames),
        2 => Just(BlobOp::Reopen),
        2 => (prop_oneof![Just(0u64), Just(2000), Just(u64::MAX)], prop_oneof![Just(1u64), Just(4000), Just(u64::MAX)])
            .prop_map(|(below, target)| BlobOp::Compact(below, target)),
        4 => (prop_oneof![Just(0u64), Just(2000), Just(u64::MAX)], prop_oneof![Just(1u64), Just(4000), Just(u64::MAX)])
            .prop_map(|(below, target)| BlobOp::CompactTiered(below, target)),
    ]
}

/// Ids that no generated blob has, of both kinds.
fn absent_ids() -> [ContentId; 3] {
    [
        ContentId::Blob(Oid::ZERO),
        ContentId::Lfs(Sha256::ZERO),
        ContentId::Lfs(Sha256::from_bytes([0xaa; 32])),
    ]
}

proptest! {
    #![proptest_config(config(40))]

    #[test]
    fn blob_store_matches_its_model(ops in proptest::collection::vec(blob_op(), 1..12)) {
        let dir = TempDir::new("blob-model");
        let donor_dir = TempDir::new("blob-model-donor");
        let mut store = BlobStore::open(dir.path()).unwrap();
        // Content and whether it is addressed as an LFS object. Equal
        // content under the two kinds is two blobs, and the generator
        // makes that happen.
        let mut model: BTreeSet<(Vec<u8>, bool)> = BTreeSet::new();
        let mut serial = 0u32;
        for op in ops {
            serial += 1;
            match op {
                BlobOp::Insert(blobs) => {
                    let mut batch = store.batch().unwrap();
                    let (mut new, mut duplicates) = (0u64, 0u64);
                    for (content, lfs) in blobs {
                        let id = content_id(&content, lfs);
                        let known = model.contains(&(content.clone(), lfs));
                        prop_assert_eq!(batch.add(&id, &content).unwrap(), !known);
                        if known { duplicates += 1 } else { new += 1 }
                        model.insert((content, lfs));
                    }
                    prop_assert_eq!(batch.len(), new);
                    prop_assert_eq!(batch.is_empty(), new == 0);
                    let report = batch.commit().unwrap();
                    prop_assert_eq!(report.duplicates, duplicates);
                    prop_assert_eq!(report.segment.as_ref().map(|s| s.frames), (new > 0).then_some(new));
                }
                BlobOp::InsertFrames(blobs) => {
                    // A fresh donor store plays the server.
                    let donor = BlobStore::open(&donor_dir.join(&format!("d{serial}"))).unwrap();
                    let mut donor_batch = donor.batch().unwrap();
                    let mut ids = Vec::new();
                    for (content, lfs) in &blobs {
                        let id = content_id(content, *lfs);
                        donor_batch.add(&id, content).unwrap();
                        ids.push(id);
                    }
                    donor_batch.commit().unwrap();
                    let mut batch = store.batch().unwrap();
                    let mut wire = Vec::new();
                    let serving = donor.snapshot();
                    for id in &ids {
                        wire.push(serving.frame(id).unwrap().as_bytes().to_vec());
                    }
                    drop(serving);
                    prop_assert_eq!(wire.len(), blobs.len());
                    for (bytes, (content, lfs)) in wire.iter().zip(blobs) {
                        let known = model.contains(&(content.clone(), lfs));
                        prop_assert_eq!(batch.add_frame(bytes).unwrap(), !known);
                        model.insert((content, lfs));
                    }
                    batch.commit().unwrap();
                }
                BlobOp::Reopen => {
                    drop(store);
                    store = BlobStore::open(dir.path()).unwrap();
                    prop_assert!(store.recovery().is_clean(), "{:?}", store.recovery());
                }
                BlobOp::Compact(below, target) => {
                    let options = CompactOptions { merge_segments_below: below, target_segment_bytes: target };
                    let before = store.stats();
                    let report = store.compact(&options).unwrap();
                    let after = store.stats();
                    prop_assert_eq!(after.unindexed_segments, 0);
                    prop_assert_eq!(report.dropped_damaged, 0);
                    if report.index_rebuilt {
                        prop_assert_eq!(report.indexed_blobs, model.len() as u64);
                    }
                    if below == u64::MAX && before.segments >= 2 {
                        // Everything was merged: no blob is stored twice.
                        prop_assert_eq!(after.frames, model.len() as u64);
                        prop_assert_eq!(report.merged_segments, before.segments);
                    }
                    if below == 0 {
                        prop_assert_eq!(after.segments, before.segments);
                    }
                    // Nothing left to do: a second call is a no-op.
                    prop_assert_eq!(store.compact(&CompactOptions { merge_segments_below: 0, ..options }).unwrap(), hr_store::BlobCompaction::default());
                    prop_assert!(store.stats().index_runs <= 1);
                }
                BlobOp::CompactTiered(below, target) => {
                    let options = CompactOptions { merge_segments_below: below, target_segment_bytes: target };
                    let before = store.stats();
                    let report = store.compact_tiered(&options).unwrap();
                    let after = store.stats();
                    prop_assert_eq!(after.unindexed_segments, 0);
                    prop_assert_eq!(after.unindexed_frames, 0);
                    prop_assert_eq!(report.dropped_damaged, 0);
                    if before.unindexed_segments == 0 {
                        // Nothing new: nothing is read, written or removed.
                        prop_assert_eq!(report, hr_store::BlobCompaction::default());
                        prop_assert_eq!(after, before);
                    } else {
                        prop_assert!(report.index_rebuilt);
                        // The new run replaces the runs it took in.
                        prop_assert_eq!(after.index_runs, before.index_runs - report.merged_index_runs + 1);
                        prop_assert!(report.indexed_blobs <= model.len() as u64);
                    }
                    if below == 0 {
                        prop_assert_eq!(after.segments, before.segments);
                    }
                    // A second call finds nothing to do.
                    prop_assert_eq!(store.compact_tiered(&options).unwrap(), hr_store::BlobCompaction::default());
                }
            }
            let snapshot = store.snapshot();
            assert_blobs_match(&snapshot, model.iter().map(|(content, lfs)| (&content[..], *lfs)));
            for id in absent_ids() {
                assert_blob_missing(&snapshot, &id);
            }
            let stats = snapshot.stats();
            prop_assert!(stats.frames >= model.len() as u64);
            prop_assert_eq!(stats.segments, snapshot.segments().len());
            prop_assert_eq!(snapshot.verify(2).unwrap(), stats.frames);
        }
        // Whatever the history, a read-only open beside the writer agrees.
        let reader = BlobStore::open_read_only(dir.path()).unwrap();
        assert_blobs_match(&reader.snapshot(), model.iter().map(|(content, lfs)| (&content[..], *lfs)));
    }
}
