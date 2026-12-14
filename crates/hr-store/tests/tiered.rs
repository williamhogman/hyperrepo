//! The blob index in tiers: what a compaction costs, and what it leaves.
//!
//! `BlobStore::compact_tiered` exists because of one review finding: with
//! a single index run, every compaction sorted and rewrote one slot per
//! blob in the store, however few blobs were new. These tests hold the
//! repair to counters, which do not depend on the machine: the slots a
//! compaction writes follow what was added, the number of index runs
//! stays logarithmic, and nothing is ever lost on the way.
//!
//! The runs of the tree store are kept in tiers by the same rule
//! (`TreeStore::compact_tiered`). Its tests are at the end of this file
//! and count the same way: runs, and bytes written against bytes added.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use hr_store::{BlobCompaction, BlobStore, CompactOptions, TreeCompaction, TreeStore};

use common::{
    TempDir, Tree, assert_blobs_match, content_id, file_names, synthetic_blob, synthetic_tree,
};

fn add(store: &BlobStore, blobs: &[Vec<u8>]) {
    let mut batch = store.batch().unwrap();
    for content in blobs {
        assert!(batch.add(&content_id(content, false), content).unwrap());
    }
    batch.commit().unwrap();
}

fn blobs(seeds: std::ops::Range<u64>) -> Vec<Vec<u8>> {
    seeds.map(|seed| synthetic_blob(seed, 400)).collect()
}

fn assert_all(store: &BlobStore, all: &[Vec<u8>]) {
    assert_blobs_match(&store.snapshot(), all.iter().map(|content| (&content[..], false)));
}

/// The finding, as a counter: a store of 2,000 blobs with one index run,
/// then ten new blobs. The full compaction writes 2,010 slots; the tiered
/// one writes ten and leaves the large run untouched on disk.
#[test]
fn a_tiered_compaction_writes_what_was_added() {
    let options = CompactOptions::default();
    let full_dir = TempDir::new("tiered-full");
    let tiered_dir = TempDir::new("tiered-tiered");
    let old = blobs(0..2000);
    let new = blobs(2000..2010);
    let mut all = old.clone();
    all.extend(new.iter().cloned());
    for (dir, tiered) in [(&full_dir, false), (&tiered_dir, true)] {
        let store = BlobStore::open(dir.path()).unwrap();
        for part in old.chunks(100) {
            add(&store, part);
        }
        let first = store.compact(&options).unwrap();
        assert_eq!(first.indexed_blobs, 2000);
        let big_index: Vec<String> =
            file_names(dir.path()).into_iter().filter(|name| name.ends_with(".idx")).collect();
        assert_eq!(big_index.len(), 1);
        let before = std::fs::metadata(dir.join(&big_index[0])).unwrap();

        add(&store, &new);
        assert_eq!(store.stats().unindexed_frames, 10);
        let report =
            if tiered { store.compact_tiered(&options) } else { store.compact(&options) }.unwrap();
        let stats = store.stats();
        assert_eq!((stats.unindexed_segments, stats.unindexed_frames), (0, 0));
        if tiered {
            assert_eq!((report.indexed_blobs, report.merged_index_runs), (10, 0), "{report:?}");
            assert_eq!(stats.index_runs, 2);
            // The large run is the same file as before: not rewritten.
            let after = std::fs::metadata(dir.join(&big_index[0])).unwrap();
            assert_eq!(
                (after.len(), after.modified().unwrap()),
                (before.len(), before.modified().unwrap())
            );
        } else {
            assert_eq!((report.indexed_blobs, report.merged_index_runs), (2010, 1), "{report:?}");
            assert_eq!(stats.index_runs, 1);
            assert!(!dir.join(&big_index[0]).exists(), "the full compaction replaces the run");
        }
        assert_all(&store, &all);
        drop(store);
        let reopened = BlobStore::open(dir.path()).unwrap();
        assert!(reopened.recovery().is_clean(), "{:?}", reopened.recovery());
        assert_eq!(reopened.stats().index_runs, if tiered { 2 } else { 1 });
        assert_all(&reopened, &all);
    }
}

/// Many small batches, a tiered compaction after each, as a server's
/// ingest runs it. The number of index runs stays logarithmic, the slots
/// written in total stay within a logarithmic factor of the blobs, small
/// segments do not pile up, and every blob stays readable throughout.
#[test]
fn tiers_stay_logarithmic_over_many_batches() {
    const ROUNDS: u64 = 300;
    const PER_ROUND: u64 = 8;
    let dir = TempDir::new("tiered-rounds");
    let store = BlobStore::open(dir.path()).unwrap();
    let options =
        CompactOptions { merge_segments_below: 64 << 10, target_segment_bytes: 256 << 10 };
    let mut all: Vec<Vec<u8>> = Vec::new();
    let (mut written, mut max_runs, mut max_segments) = (0u64, 0usize, 0usize);
    for round in 0..ROUNDS {
        let batch = blobs(round * PER_ROUND..(round + 1) * PER_ROUND);
        add(&store, &batch);
        all.extend(batch);
        let report = store.compact_tiered(&options).unwrap();
        assert!(report.index_rebuilt);
        assert_eq!((report.dropped_damaged, report.dropped_duplicates), (0, 0));
        written += report.indexed_blobs;
        let stats = store.stats();
        assert_eq!(stats.unindexed_segments, 0);
        assert_eq!(stats.frames, all.len() as u64, "no duplicate frames are kept");
        max_runs = max_runs.max(stats.index_runs);
        max_segments = max_segments.max(stats.segments);
        if round % 37 == 0 {
            assert_all(&store, &all);
        }
    }
    let total = ROUNDS * PER_ROUND;
    println!(
        "{total} blobs in {ROUNDS} batches: {written} slots written, at most {max_runs} index \
         runs and {max_segments} segments"
    );
    // log2(2400) is 11.2. A single index run rewritten every round would
    // have written ROUNDS * total / 2 = 360,000 slots.
    assert!(max_runs <= 12, "{max_runs} index runs");
    assert!(written <= total * 12, "{written} slots written for {total} blobs");
    assert_all(&store, &all);
    assert_eq!(store.snapshot().verify(2).unwrap(), total);

    // A full compaction afterwards folds every tier into one run.
    let full = store.compact(&options).unwrap();
    assert_eq!(full.indexed_blobs, total);
    assert_eq!(store.stats().index_runs, 1);
    assert_all(&store, &all);
    drop(store);
    let reopened = BlobStore::open(dir.path()).unwrap();
    assert!(reopened.recovery().is_clean(), "{:?}", reopened.recovery());
    assert_all(&reopened, &all);
    // And with nothing new, neither compaction does anything.
    assert_eq!(reopened.compact_tiered(&options).unwrap(), BlobCompaction::default());
}

/// A blob held twice under one index run, whose slot names the newer
/// copy. A tiered compaction then merges the newer copy's segment away
/// and keeps the older copy's segment. The older copy must come out with
/// a slot of its own: the new index run is built from the footers of the
/// segments that stay, not from the slots of the run it replaces.
#[test]
fn a_blob_in_two_segments_keeps_a_slot_when_one_is_merged_away() {
    let dir = TempDir::new("tiered-duplicate");
    let store = BlobStore::open(dir.path()).unwrap();
    let keep = CompactOptions { merge_segments_below: 0, target_segment_bytes: 1 << 20 };
    // Segment 1: six small blobs and one of 300 kB that zstd cannot
    // shrink, so the segment is too large to be merged below.
    let shared = blobs(0..6);
    let mut state = 0x1234_5678u64;
    let large: Vec<u8> = (0..300_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect();
    let mut first = shared.clone();
    first.push(large.clone());
    // Segment 2: the six small blobs again. Two batches filled side by
    // side each find the store without the blobs, so both write them.
    // (Until 2026-11-22 this test made the second segment with
    // `import_segment`, which is deleted; the state it needs is the same.)
    let mut beside = store.batch().unwrap();
    for content in &shared {
        assert!(beside.add(&content_id(content, false), content).unwrap());
    }
    add(&store, &first);
    assert_eq!(beside.commit().unwrap().segment.map(|segment| segment.number), Some(2));
    // One index run over both: for the six, its slot names segment 2.
    let report = store.compact_tiered(&keep).unwrap();
    assert_eq!((report.indexed_blobs, store.stats().frames), (7, 13));

    // Ten new blobs. The run of seven is taken in (7 < 2 * 10), segment 1
    // stays (too large), segments 2 and 3 are merged: the six are found
    // in segment 1 and dropped from the merge.
    let more = blobs(6..16);
    add(&store, &more);
    let merge = CompactOptions { merge_segments_below: 100 << 10, target_segment_bytes: 1 << 20 };
    let report = store.compact_tiered(&merge).unwrap();
    assert_eq!(
        (report.merged_index_runs, report.merged_segments, report.dropped_duplicates),
        (1, 2, 6),
        "{report:?}"
    );
    assert_eq!(report.indexed_blobs, 17);
    let mut all = shared;
    all.push(large);
    all.extend(more);
    assert_all(&store, &all);
    assert_eq!(store.stats().frames, 17);
    assert!(dir.join("0000000001.seg").exists(), "the large segment was left alone");
    drop(store);
    let reopened = BlobStore::open(dir.path()).unwrap();
    assert!(reopened.recovery().is_clean(), "{:?}", reopened.recovery());
    assert_all(&reopened, &all);
}

fn add_trees(store: &TreeStore, trees: &[Tree]) -> u64 {
    let mut batch = store.batch().unwrap();
    for tree in trees {
        assert!(batch.add(&tree.record()).unwrap());
    }
    batch.commit().unwrap().bytes
}

fn trees(seeds: std::ops::Range<u64>) -> Vec<Tree> {
    seeds.map(|seed| synthetic_tree(seed, 6)).collect()
}

/// README rule 10 and the doc of `TreeStore::compact_tiered`, for the
/// tree store: called after every batch, it keeps the number of runs
/// logarithmic in the number of batches, and rewrites each record only a
/// logarithmic number of times. Both are counters. A `compact_tiered`
/// that merges nothing leaves one run per batch; one that merges every
/// run every time (what `compact_all` does) writes the store again for
/// every batch. Until 2026-11-22 no test of the crate failed for either.
#[test]
fn tree_runs_stay_logarithmic_and_records_are_rewritten_a_logarithmic_number_of_times() {
    const BATCHES: u64 = 256;
    const TREES_PER_BATCH: u64 = 4;
    // log2 of the number of batches.
    const LOG: u64 = 8;
    let dir = TempDir::new("tiered-trees");
    let store = TreeStore::open(dir.path()).unwrap();
    let (mut added, mut rewritten) = (0u64, 0u64);
    let (mut most_runs, mut compactions) = (0usize, 0u64);
    for batch in 0..BATCHES {
        let first = batch * TREES_PER_BATCH;
        added += add_trees(&store, &trees(first..first + TREES_PER_BATCH));
        let report = store.compact_tiered().unwrap();
        if report.merged_runs == 0 {
            assert_eq!(report, TreeCompaction::default());
        } else {
            assert!(report.merged_runs >= 2, "{report:?}");
            assert_eq!((report.dropped_duplicates, report.dropped_damaged), (0, 0), "{report:?}");
            compactions += 1;
            rewritten += report.bytes_after;
        }
        most_runs = most_runs.max(store.stats().runs);
    }
    let amplification = rewritten as f64 / added as f64;
    println!(
        "tiered trees: {BATCHES} batches, {compactions} compactions, at most {most_runs} runs, \
         {rewritten} bytes rewritten for {added} bytes added ({amplification:.2} times)"
    );
    assert!(compactions > BATCHES / 4, "tiered compaction merges: {compactions}");
    // One run per batch would be 256; a full merge per batch would write
    // about 128 times what was added. The bounds leave a factor of two
    // over the logarithm for the fixed 1,096 bytes of every run file.
    assert!(most_runs as u64 <= 2 * LOG, "at most {most_runs} runs after {BATCHES} batches");
    assert!(amplification <= 2.0 * LOG as f64, "{amplification:.2} times the bytes added");
    let stats = store.stats();
    assert_eq!(stats.records, BATCHES * TREES_PER_BATCH);
    assert_eq!(store.snapshot().verify().unwrap(), stats.records);
}

/// "Leaves the large ones alone", for the tree store: a small batch
/// beside a large run is not merged into it, small runs are merged with
/// each other, and the large run's file is not touched by either.
#[test]
fn a_tiered_tree_compaction_leaves_the_large_run_alone() {
    let dir = TempDir::new("tiered-trees-large");
    let store = TreeStore::open(dir.path()).unwrap();
    let large_bytes = add_trees(&store, &trees(0..600));
    let large = dir.join("0000000001.run");
    let before = std::fs::metadata(&large).unwrap();

    // One small run beside it: nothing to merge.
    let small_bytes = add_trees(&store, &trees(600..603));
    assert!(large_bytes > 20 * small_bytes);
    assert_eq!(store.compact_tiered().unwrap(), TreeCompaction::default());
    assert_eq!(store.stats().runs, 2);

    // A second small run: the two small ones are merged, the large one
    // stays out of it.
    add_trees(&store, &trees(603..606));
    let report = store.compact_tiered().unwrap();
    assert_eq!((report.merged_runs, report.records), (2, 6), "{report:?}");
    assert!(report.bytes_before < large_bytes / 10, "{report:?}");
    assert_eq!(store.stats().runs, 2);
    let after = std::fs::metadata(&large).unwrap();
    assert_eq!(
        (after.len(), after.modified().unwrap()),
        (before.len(), before.modified().unwrap()),
        "the large run was not rewritten"
    );
    assert_eq!(
        file_names(dir.path()),
        ["0000000001.run", "0000000004.run"],
        "the two small runs became one"
    );

    // The full compaction is the one that takes it in.
    let report = store.compact_all().unwrap();
    assert_eq!((report.merged_runs, report.records), (2, 606), "{report:?}");
    assert!(!large.exists());
    assert_eq!(store.snapshot().verify().unwrap(), 606);
}
