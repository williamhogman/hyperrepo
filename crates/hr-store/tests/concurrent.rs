//! Readers running while a writer inserts and compacts.
//!
//! The outcome does not depend on scheduling: at any moment a reader may
//! ask for any id that was acknowledged before it took its snapshot, and
//! must get exactly the right bytes. How the threads interleave only
//! decides which of those reads happen.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use hr_core::{ContentId, Oid};
use hr_store::{BlobStore, CompactOptions, TreeStore};

use common::{TempDir, Tree, content_id, files_with_extension, synthetic_blob, synthetic_tree};

const BATCHES: usize = 30;
const PER_BATCH: usize = 6;
const READERS: usize = 4;

/// A small deterministic generator per reader thread.
fn next(state: &mut u64) -> usize {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    usize::try_from(*state % (1 << 30)).unwrap()
}

#[test]
fn tree_readers_never_miss_an_acknowledged_record() {
    let dir = TempDir::new("concurrent-tree");
    let store = TreeStore::open(dir.path()).unwrap();
    let trees: Vec<(Tree, Vec<u8>)> = (0..BATCHES * PER_BATCH)
        .map(|i| {
            let tree = synthetic_tree(i as u64, 3 + i % 5);
            let record = tree.record();
            (tree, record)
        })
        .collect();
    // Trees with an index below this are committed.
    let acknowledged = AtomicUsize::new(0);
    let done = AtomicBool::new(false);
    let reads = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        for reader in 0..READERS {
            let (store, trees, acknowledged, done, reads) =
                (&store, &trees, &acknowledged, &done, &reads);
            scope.spawn(move || {
                let mut state = 0x1234_5678_9abc_def1u64 + reader as u64;
                // A snapshot and a view held across everything the writer
                // does, compactions that remove the files included.
                let mut held = None;
                while !done.load(Ordering::Acquire) {
                    // Read the count first: everything below it was
                    // committed before the snapshot is taken.
                    let limit = acknowledged.load(Ordering::Acquire);
                    let snapshot = store.snapshot();
                    if limit == 0 {
                        std::thread::yield_now();
                        continue;
                    }
                    let (tree, record) = &trees[next(&mut state) % limit];
                    let view = snapshot.get(&tree.oid).unwrap();
                    assert_eq!(view.as_bytes(), &record[..]);
                    let entry = &tree.entries[next(&mut state) % tree.entries.len()];
                    let found = snapshot.lookup(&tree.oid, entry.as_ref().name()).unwrap();
                    assert_eq!(found, Some(entry.as_ref()));
                    assert!(snapshot.get(&Oid::ZERO).unwrap_err().is_missing());
                    reads.fetch_add(1, Ordering::Relaxed);
                    if held.is_none() && limit >= PER_BATCH * 2 {
                        held = Some((snapshot.into_arc(), limit));
                    }
                }
                // The old snapshot still reads everything it could read
                // when it was taken, from files that are long gone. (A
                // reader that was never scheduled early takes one now.)
                let (snapshot, limit) = held.unwrap_or_else(|| {
                    let limit = acknowledged.load(Ordering::Acquire);
                    (store.snapshot().into_arc(), limit)
                });
                for (tree, record) in &trees[..limit] {
                    assert_eq!(snapshot.get(&tree.oid).unwrap().as_bytes(), &record[..]);
                }
            });
        }

        for batch in 0..BATCHES {
            let mut writer = store.batch().unwrap();
            for (_, record) in &trees[batch * PER_BATCH..(batch + 1) * PER_BATCH] {
                assert!(writer.add(record).unwrap());
            }
            writer.commit().unwrap();
            acknowledged.store((batch + 1) * PER_BATCH, Ordering::Release);
            if batch % 2 == 1 {
                store.compact_tiered().unwrap();
            }
            if batch % 10 == 9 {
                store.compact_all().unwrap();
                assert_eq!(store.stats().runs, 1);
            }
        }
        // Let the readers see the final state at least once.
        let target = reads.load(Ordering::Relaxed) + READERS * 50;
        while reads.load(Ordering::Relaxed) < target {
            std::thread::yield_now();
        }
        done.store(true, Ordering::Release);
    });

    assert_eq!(store.stats().records, (BATCHES * PER_BATCH) as u64);
    assert_eq!(files_with_extension(dir.path(), "run").len(), 1);
    assert!(reads.load(Ordering::Relaxed) >= READERS * 50);
}

#[test]
fn blob_readers_never_miss_an_acknowledged_blob() {
    let dir = TempDir::new("concurrent-blob");
    let store = BlobStore::open(dir.path()).unwrap();
    let blobs: Vec<(ContentId, Vec<u8>)> = (0..BATCHES * PER_BATCH)
        .map(|i| {
            let content = synthetic_blob(i as u64, 2000);
            (content_id(&content, i % 4 == 0), content)
        })
        .collect();
    let acknowledged = AtomicUsize::new(0);
    let done = AtomicBool::new(false);
    let reads = AtomicUsize::new(0);
    let merge_all = CompactOptions { merge_segments_below: u64::MAX, target_segment_bytes: 20_000 };
    let index_only = CompactOptions { merge_segments_below: 0, target_segment_bytes: 0 };

    std::thread::scope(|scope| {
        for reader in 0..READERS {
            let (store, blobs, acknowledged, done, reads) =
                (&store, &blobs, &acknowledged, &done, &reads);
            scope.spawn(move || {
                let mut state = 0x0fed_cba9_8765_4321u64 + reader as u64;
                let mut out = Vec::new();
                let mut held = None;
                while !done.load(Ordering::Acquire) {
                    let limit = acknowledged.load(Ordering::Acquire);
                    if limit == 0 {
                        std::thread::yield_now();
                        continue;
                    }
                    let (id, content) = &blobs[next(&mut state) % limit];
                    // Half the reads go through the store's own call,
                    // half through a snapshot.
                    if next(&mut state).is_multiple_of(2) {
                        store.get(id, &mut out).unwrap();
                    } else {
                        let snapshot = store.snapshot();
                        snapshot.get(id, &mut out).unwrap();
                        if held.is_none() && limit >= PER_BATCH * 2 {
                            held = Some((snapshot.into_arc(), limit));
                        }
                    }
                    assert_eq!(&out, content);
                    reads.fetch_add(1, Ordering::Relaxed);
                }
                let (snapshot, limit) = held.unwrap_or_else(|| {
                    let limit = acknowledged.load(Ordering::Acquire);
                    (store.snapshot().into_arc(), limit)
                });
                for (id, content) in &blobs[..limit] {
                    snapshot.get(id, &mut out).unwrap();
                    assert_eq!(&out, content);
                }
            });
        }

        // Two batches are filled at the same time, as two fetch streams
        // would; their commits are serialized by the store.
        for pair in 0..BATCHES / 2 {
            let (first, second) = (pair * 2, pair * 2 + 1);
            std::thread::scope(|writers| {
                for batch in [first, second] {
                    let (store, blobs) = (&store, &blobs);
                    writers.spawn(move || {
                        let mut writer = store.batch().unwrap();
                        for (id, content) in &blobs[batch * PER_BATCH..(batch + 1) * PER_BATCH] {
                            assert!(writer.add(id, content).unwrap());
                        }
                        writer.commit().unwrap();
                    });
                }
            });
            acknowledged.store((second + 1) * PER_BATCH, Ordering::Release);
            match pair % 3 {
                0 => drop(store.compact(&index_only).unwrap()),
                1 => drop(store.compact(&merge_all).unwrap()),
                _ => {}
            }
        }
        let target = reads.load(Ordering::Relaxed) + READERS * 50;
        while reads.load(Ordering::Relaxed) < target {
            std::thread::yield_now();
        }
        done.store(true, Ordering::Release);
    });

    let report = store.compact(&merge_all).unwrap();
    assert_eq!(report.dropped_damaged, 0);
    let stats = store.stats();
    assert_eq!(stats.frames, (BATCHES * PER_BATCH) as u64);
    assert_eq!(stats.unindexed_segments, 0);
    assert_eq!(store.snapshot().verify(4).unwrap(), stats.frames);
}
