//! Corruption tests: one bit of one byte of one file is flipped, for every
//! byte of every file of a small store.
//!
//! Whatever is flipped, a read returns the right bytes or a typed error
//! that names the id and the file. It never returns other bytes and never
//! panics. Where the flip lands decides which error:
//!
//! - in a record or a frame: exactly that one id is reported corrupt, and
//!   every other id reads as before;
//! - anywhere else (a prelude, header, fanout, index, footer or trailer):
//!   the file fails its check at open and is reported as damaged; its ids
//!   are then missing, which is what a caller repairs by fetching.
//!
//! No byte of any file is outside a checksum, so no flip goes unnoticed.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::path::Path;

use hr_core::Oid;
use hr_store::{BlobStore, CompactOptions, FrameError, StoreError, TreeStore};

use common::{
    TempDir, Tree, assert_blobs_match, assert_trees_match, content_id, file_names, synthetic_blob,
    synthetic_tree,
};

/// Sizes of the fixed parts of the files, from FORMAT.md.
const RUN_HEADER_LEN: usize = 64;
const FANOUT_LEN: usize = 1032;
const RUN_INDEX_ENTRY_LEN: usize = 32;
const SEGMENT_PRELUDE_LEN: usize = 24;
const SEGMENT_TRAILER_LEN: usize = 64;

/// The two flips tried at each byte: one bit, and every bit.
fn flips(at: usize) -> [u8; 2] {
    [1 << (at % 8), 0xff]
}

/// A fresh directory holding `files`. The loops below then rewrite one
/// file of it per case, which is far cheaper than a directory per case; a
/// read-only open changes nothing, so the cases cannot affect each other.
fn materialize(root: &TempDir, files: &BTreeMap<String, Vec<u8>>) -> std::path::PathBuf {
    let dir = root.join("state");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, content) in files {
        std::fs::write(dir.join(name), content).unwrap();
    }
    dir
}

fn read_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    file_names(dir)
        .into_iter()
        .map(|name| (name.clone(), std::fs::read(dir.join(&name)).unwrap()))
        .collect()
}

fn names_added(before: &BTreeMap<String, Vec<u8>>, dir: &Path) -> Vec<String> {
    file_names(dir).into_iter().filter(|name| !before.contains_key(name)).collect()
}

#[test]
fn every_flipped_byte_of_a_tree_store_is_a_typed_error() {
    let root = TempDir::new("corrupt-tree");
    let dir = root.join("base");
    let store = TreeStore::open(&dir).unwrap();
    // Two runs of three trees each; `run_of` says where each tree lives.
    let mut run_of: BTreeMap<Oid, String> = BTreeMap::new();
    let mut model: BTreeMap<Oid, Tree> = BTreeMap::new();
    for batch in 0..2u64 {
        let before = read_files(&dir);
        let mut writer = store.batch().unwrap();
        let trees: Vec<Tree> = (0..3).map(|i| synthetic_tree(batch * 10 + i, 3)).collect();
        for tree in &trees {
            writer.add(&tree.record()).unwrap();
        }
        writer.commit().unwrap();
        let run = names_added(&before, &dir).remove(0);
        for tree in trees {
            run_of.insert(tree.oid, run.clone());
            model.insert(tree.oid, tree);
        }
    }
    drop(store);
    let files = read_files(&dir);
    assert_eq!(files.len(), 2);

    let state = materialize(&root, &files);
    let (mut at_open, mut on_read) = (0u32, 0u32);
    for (name, good) in &files {
        let records_at = RUN_HEADER_LEN + FANOUT_LEN + 3 * RUN_INDEX_ENTRY_LEN;
        for at in 0..good.len() {
            for flip in flips(at) {
                let mut bad = good.clone();
                bad[at] ^= flip;
                std::fs::write(state.join(name), &bad).unwrap();
                let store = TreeStore::open_read_only(&state).unwrap();
                let snapshot = store.snapshot();
                let damaged_at_open = !store.recovery().damaged.is_empty();
                let mut corrupt = 0;
                for (oid, tree) in &model {
                    let here = &run_of[oid] == name;
                    match snapshot.get(oid) {
                        Ok(view) => assert_eq!(view.as_bytes(), &tree.record()[..], "{name}@{at}"),
                        Err(StoreError::CorruptRecord { tree: named, path, .. }) => {
                            assert!(here && !damaged_at_open, "{name}@{at}");
                            assert_eq!(named, *oid);
                            assert_eq!(path, state.join(name));
                            assert!(snapshot.lookup(oid, b"x").unwrap_err().is_corrupt());
                            corrupt += 1;
                        }
                        Err(StoreError::Missing { .. }) => {
                            assert!(
                                here && damaged_at_open,
                                "{name}@{at}: missing without a report"
                            );
                        }
                        Err(other) => panic!("{name}@{at}: unexpected {other:?}"),
                    }
                }
                if at < records_at {
                    // Header, fanout or index: the run is refused whole.
                    assert_eq!(store.recovery().damaged.len(), 1, "{name}@{at}");
                    assert!(store.recovery().damaged[0].0.ends_with(name));
                    assert_eq!(snapshot.stats().runs, 1);
                    at_open += 1;
                } else {
                    // A record: that record alone is unreadable.
                    assert!(store.recovery().is_clean(), "{name}@{at}");
                    assert_eq!(corrupt, 1, "{name}@{at}");
                    assert!(snapshot.verify().unwrap_err().is_corrupt());
                    on_read += 1;
                }
            }
        }
        std::fs::write(state.join(name), good).unwrap();
    }
    assert!(at_open > 2000 && on_read > 500, "{at_open} {on_read}");
}

#[test]
fn every_flipped_byte_of_a_blob_store_is_a_typed_error() {
    let root = TempDir::new("corrupt-blob");
    let dir = root.join("base");
    let store = BlobStore::open(&dir).unwrap();
    // Three segments of three blobs each, an index run over the first two.
    let mut segment_of: BTreeMap<Vec<u8>, String> = BTreeMap::new();
    for batch in 0..3u64 {
        let before = read_files(&dir);
        let mut writer = store.batch().unwrap();
        let blobs: Vec<Vec<u8>> = (0..3).map(|i| synthetic_blob(batch * 10 + i, 200)).collect();
        for content in &blobs {
            writer.add(&content_id(content, false), content).unwrap();
        }
        writer.commit().unwrap();
        let segment = names_added(&before, &dir).remove(0);
        for content in blobs {
            segment_of.insert(content, segment.clone());
        }
        if batch == 1 {
            let options = CompactOptions { merge_segments_below: 0, target_segment_bytes: 0 };
            assert!(store.compact(&options).unwrap().index_rebuilt);
        }
    }
    drop(store);
    let files = read_files(&dir);
    assert_eq!(files.len(), 4);
    let index_name = files.keys().find(|name| name.ends_with(".idx")).unwrap().clone();

    let state = materialize(&root, &files);
    let (mut at_open, mut on_read) = (0u32, 0u32);
    let mut out = Vec::new();
    for (name, good) in &files {
        // Where the frames of a segment end is the first field of its trailer.
        let frames = if name.ends_with(".seg") {
            let trailer = &good[good.len() - SEGMENT_TRAILER_LEN..];
            let end = u64::from_le_bytes(trailer[..8].try_into().unwrap());
            SEGMENT_PRELUDE_LEN..usize::try_from(end).unwrap()
        } else {
            0..0
        };
        for at in 0..good.len() {
            for flip in flips(at) {
                let mut bad = good.clone();
                bad[at] ^= flip;
                std::fs::write(state.join(name), &bad).unwrap();
                let store = BlobStore::open_read_only(&state).unwrap();
                let snapshot = store.snapshot();
                let recovery = store.recovery();
                let mut corrupt = 0;
                for (content, segment) in &segment_of {
                    let id = content_id(content, false);
                    let here = segment == name;
                    match snapshot.get(&id, &mut out) {
                        Ok(()) => assert_eq!(&out, content, "{name}@{at}"),
                        Err(StoreError::CorruptFrame { id: named, path, error }) => {
                            assert!(here && recovery.damaged.is_empty(), "{name}@{at}");
                            assert_eq!(named, id.into());
                            assert_eq!(path, state.join(name));
                            assert!(
                                matches!(
                                    error,
                                    FrameError::Checksum
                                        | FrameError::Magic
                                        | FrameError::Header
                                        | FrameError::Encoding
                                        | FrameError::Mismatch
                                        | FrameError::Length
                                ),
                                "{name}@{at}: {error:?}"
                            );
                            assert!(out.is_empty());
                            assert!(snapshot.frame(&id).unwrap_err().is_corrupt());
                            corrupt += 1;
                        }
                        Err(StoreError::Missing { .. }) => {
                            assert!(
                                here && !recovery.damaged.is_empty(),
                                "{name}@{at}: missing without a report"
                            );
                        }
                        Err(other) => panic!("{name}@{at}: unexpected {other:?}"),
                    }
                }
                if frames.contains(&at) {
                    // A frame: that blob alone is unreadable.
                    assert!(recovery.is_clean(), "{name}@{at}");
                    assert_eq!(corrupt, 1, "{name}@{at}");
                    assert!(snapshot.verify(1).unwrap_err().is_corrupt());
                    on_read += 1;
                } else {
                    // Structure: the file is refused whole. The index run
                    // holds nothing the segments lack, so losing it loses
                    // no blob.
                    assert_eq!(recovery.damaged.len(), 1, "{name}@{at}");
                    assert!(recovery.damaged[0].0.ends_with(name));
                    assert_eq!(corrupt, 0);
                    if *name == index_name {
                        assert_blobs_match(&snapshot, segment_of.keys().map(|c| (&c[..], false)));
                    }
                    at_open += 1;
                }
            }
        }
        std::fs::write(state.join(name), good).unwrap();
    }
    assert!(at_open > 5000 && on_read > 500, "{at_open} {on_read}");
}

#[test]
fn a_damaged_record_or_blob_is_repaired_by_inserting_it_again() {
    let root = TempDir::new("corrupt-repair");

    // Trees: damage one record of the only run, on disk.
    let tree_dir = root.join("trees");
    let trees: Vec<Tree> = (0..3).map(|i| synthetic_tree(i, 4)).collect();
    let model: BTreeMap<Oid, Tree> = trees.iter().map(|t| (t.oid, t.clone())).collect();
    {
        let store = TreeStore::open(&tree_dir).unwrap();
        let mut writer = store.batch().unwrap();
        for tree in &trees {
            writer.add(&tree.record()).unwrap();
        }
        writer.commit().unwrap();
    }
    let run = tree_dir.join(&file_names(&tree_dir)[0]);
    let mut bytes = std::fs::read(&run).unwrap();
    let last = bytes.len() - 9;
    bytes[last] ^= 0x40;
    std::fs::write(&run, &bytes).unwrap();
    let store = TreeStore::open(&tree_dir).unwrap();
    assert!(store.recovery().is_clean(), "damage inside a record is found on read, not at open");
    let broken: Vec<&Tree> =
        trees.iter().filter(|t| store.snapshot().get(&t.oid).is_err()).collect();
    assert_eq!(broken.len(), 1);
    assert!(store.contains(&broken[0].oid), "the index still names it");
    // Adding it again is not a duplicate: the stored copy does not count.
    let mut writer = store.batch().unwrap();
    for tree in &trees {
        assert_eq!(writer.add(&tree.record()).unwrap(), tree.oid == broken[0].oid);
    }
    assert_eq!(writer.commit().unwrap().records, 1);
    assert_trees_match(&store.snapshot(), &model);
    // A compaction keeps the newer, intact copy and drops the damaged
    // one, and says that what it dropped was damaged, not a duplicate.
    let report = store.compact_all().unwrap();
    assert_eq!(
        (report.records, report.dropped_duplicates, report.dropped_damaged, report.lost_trees),
        (3, 0, 1, 0)
    );
    assert_trees_match(&store.snapshot(), &model);
    assert_eq!(store.snapshot().verify().unwrap(), 3);

    // Blobs: damage one frame of the only segment, which an index covers.
    let blob_dir = root.join("blobs");
    let blobs: Vec<Vec<u8>> = (0..3).map(|i| synthetic_blob(i, 500)).collect();
    let index_only = CompactOptions { merge_segments_below: 0, target_segment_bytes: 0 };
    {
        let store = BlobStore::open(&blob_dir).unwrap();
        let mut writer = store.batch().unwrap();
        for content in &blobs {
            writer.add(&content_id(content, false), content).unwrap();
        }
        writer.commit().unwrap();
        store.compact(&index_only).unwrap();
    }
    let segment =
        blob_dir.join(file_names(&blob_dir).iter().find(|n| n.ends_with(".seg")).unwrap());
    let mut bytes = std::fs::read(&segment).unwrap();
    bytes[SEGMENT_PRELUDE_LEN + 70] ^= 0x01;
    std::fs::write(&segment, &bytes).unwrap();
    let store = BlobStore::open(&blob_dir).unwrap();
    assert!(store.recovery().is_clean());
    let mut out = Vec::new();
    let broken: Vec<&Vec<u8>> =
        blobs.iter().filter(|c| store.get(&content_id(c, false), &mut out).is_err()).collect();
    assert_eq!(broken.len(), 1);
    let mut writer = store.batch().unwrap();
    for content in &blobs {
        assert_eq!(writer.add(&content_id(content, false), content).unwrap(), content == broken[0]);
    }
    assert_eq!(writer.commit().unwrap().segment.unwrap().frames, 1);
    // The index run still points at the damaged frame; the read falls
    // through to the intact copy in the newer segment.
    assert_blobs_match(&store.snapshot(), blobs.iter().map(|c| (&c[..], false)));
    // A new index run prefers the newer copy.
    store.compact(&index_only).unwrap();
    assert_blobs_match(&store.snapshot(), blobs.iter().map(|c| (&c[..], false)));
    // Merging the segments drops the damaged frame and says so.
    let merge_all =
        CompactOptions { merge_segments_below: u64::MAX, target_segment_bytes: u64::MAX };
    let report = store.compact(&merge_all).unwrap();
    assert_eq!(
        (report.merged_segments, report.dropped_damaged, report.dropped_duplicates),
        (2, 1, 0)
    );
    assert_blobs_match(&store.snapshot(), blobs.iter().map(|c| (&c[..], false)));
    assert_eq!(store.snapshot().verify(2).unwrap(), 3);
}
