//! Crash tests: every state a crash can leave on disk, built by hand.
//!
//! A write is: fill a temporary file, sync it, rename it, sync the
//! directory. A crash can therefore leave a temporary file with any
//! prefix of the intended bytes; a compaction can also crash between
//! publishing its output and removing its inputs. Each test builds those
//! directory states from the files of real stores and requires that:
//!
//! - no acknowledged batch is lost;
//! - nothing of an unacknowledged batch is ever returned as data;
//! - the store opens, and goes on working, from every state.
//!
//! A file system that persists a rename before the data would leave a
//! final name over a short file. The write order rules that out, but the
//! tests cover it too: such a file is reported as damaged, never read.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::path::Path;

use hr_core::Oid;
use hr_store::{BlobStore, CompactOptions, Recovery, TreeStore};

use common::{
    TempDir, Tree, assert_blob_missing, assert_blobs_match, assert_tree_missing,
    assert_trees_match, content_id, file_names, synthetic_blob, synthetic_tree,
};

/// Lengths to cut a file of `len` bytes at: every length for the checks
/// that only read, and a spread of them for the checks that also write
/// (each write syncs, which is slow on macOS).
fn every_prefix(len: usize) -> impl Iterator<Item = usize> {
    0..len
}

fn some_prefixes(len: usize) -> impl Iterator<Item = usize> {
    (0..len).step_by(len / 12 + 1).chain([len.saturating_sub(1), len])
}

/// A fresh directory holding `files`.
fn materialize(root: &TempDir, files: &BTreeMap<String, Vec<u8>>) -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir =
        root.join(&format!("state-{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in files {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    dir
}

/// A directory holding `files`, for a loop of read-only checks that
/// differ in one extra file: rewriting that file is far cheaper than a
/// directory per state, and a read-only open changes nothing.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(root: &TempDir, files: &BTreeMap<String, Vec<u8>>) -> Scratch {
        Scratch(materialize(root, files))
    }

    fn with(&self, name: &str, bytes: &[u8]) -> &Path {
        std::fs::write(self.0.join(name), bytes).unwrap();
        &self.0
    }
}

/// The files of a store directory, by name.
fn read_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    file_names(dir)
        .into_iter()
        .map(|name| (name.clone(), std::fs::read(dir.join(&name)).unwrap()))
        .collect()
}

/// `files` plus one more.
fn with(files: &BTreeMap<String, Vec<u8>>, name: &str, bytes: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut files = files.clone();
    files.insert(name.to_owned(), bytes.to_vec());
    files
}

/// The names in `after` that `before` lacks.
fn added(before: &BTreeMap<String, Vec<u8>>, after: &BTreeMap<String, Vec<u8>>) -> Vec<String> {
    after.keys().filter(|name| !before.contains_key(*name)).cloned().collect()
}

// ---------------------------------------------------------------- trees

fn tree_batches() -> Vec<Vec<Tree>> {
    (0..4u64)
        .map(|b| (0..3usize).map(|i| synthetic_tree(b * 10 + i as u64, 2 + i)).collect())
        .collect()
}

fn tree_model(batches: &[Vec<Tree>]) -> BTreeMap<Oid, Tree> {
    batches.iter().flatten().map(|tree| (tree.oid, tree.clone())).collect()
}

fn commit_trees(store: &TreeStore, batch: &[Tree]) {
    let mut writer = store.batch().unwrap();
    for tree in batch {
        writer.add(&tree.record()).unwrap();
    }
    writer.commit().unwrap();
}

/// Opens the tree store in `dir` (as a writer or read-only) and checks
/// that it holds exactly `present` and reports `missing` as missing.
fn check_trees(
    dir: &Path,
    writer: bool,
    present: &[Vec<Tree>],
    missing: &[Vec<Tree>],
) -> (TreeStore, Recovery) {
    let store = if writer { TreeStore::open(dir) } else { TreeStore::open_read_only(dir) }.unwrap();
    let snapshot = store.snapshot();
    assert_trees_match(&snapshot, &tree_model(present));
    for tree in missing.iter().flatten() {
        assert_tree_missing(&snapshot, &tree.oid);
    }
    drop(snapshot);
    let recovery = store.recovery();
    (store, recovery)
}

#[test]
fn tree_batch_torn_at_every_byte() {
    let root = TempDir::new("crash-tree-batch");
    let batches = tree_batches();
    let (acked, last) = batches.split_at(3);

    let base_dir = root.join("base");
    let store = TreeStore::open(&base_dir).unwrap();
    for batch in acked {
        commit_trees(&store, batch);
    }
    let base = read_files(&base_dir);
    commit_trees(&store, &last[0]);
    drop(store);
    let full = read_files(&base_dir);
    let new_name = added(&base, &full).remove(0);
    let new_bytes = &full[&new_name];
    assert!(new_bytes.len() > 1000);

    // Crash while the temporary file is being written, at every length,
    // and after it is complete but before the rename.
    let scratch = Scratch::new(&root, &base);
    for len in every_prefix(new_bytes.len() + 1) {
        let dir = scratch.with("tmp-4242-7.run", &new_bytes[..len]);
        let (_, recovery) = check_trees(dir, false, acked, last);
        assert_eq!(recovery.incomplete.len(), 1, "prefix {len}");
        assert!(recovery.damaged.is_empty());
        assert_eq!(read_files(dir).len(), base.len() + 1, "a read-only open removes nothing");
    }
    for len in some_prefixes(new_bytes.len()) {
        let dir = materialize(&root, &with(&base, "tmp-4242-7.run", &new_bytes[..len]));
        let (store, recovery) = check_trees(&dir, true, acked, last);
        assert_eq!(recovery.incomplete.len(), 1);
        assert_eq!(read_files(&dir), base, "the writer removed the leftover and nothing else");
        // The batch that was lost in the crash goes in again.
        commit_trees(&store, &last[0]);
        drop(store);
        let (_, recovery) = check_trees(&dir, true, &batches, &[]);
        assert!(recovery.is_clean());
    }

    // The rename is on disk and the data is not: a final name over a
    // short file. Reported as damage, set aside by a writer, never read.
    let scratch = Scratch::new(&root, &base);
    for len in every_prefix(new_bytes.len()) {
        let dir = scratch.with(&new_name, &new_bytes[..len]);
        let (_, recovery) = check_trees(dir, false, acked, last);
        assert_eq!(recovery.damaged.len(), 1, "prefix {len}");
        assert!(recovery.damaged[0].0.ends_with(&new_name));
    }
    for len in some_prefixes(new_bytes.len() - 1) {
        let dir = materialize(&root, &with(&base, &new_name, &new_bytes[..len]));
        let (store, recovery) = check_trees(&dir, true, acked, last);
        assert_eq!(recovery.damaged.len(), 1);
        assert!(dir.join(format!("{new_name}.damaged")).exists());
        assert!(!dir.join(&new_name).exists());
        commit_trees(&store, &last[0]);
        drop(store);
        let (_, recovery) = check_trees(&dir, true, &batches, &[]);
        assert!(recovery.is_clean(), "damage is reported once: {recovery:?}");
    }
    // And the complete file under its final name is the acknowledged state.
    let dir = materialize(&root, &full);
    let (_, recovery) = check_trees(&dir, false, &batches, &[]);
    assert!(recovery.is_clean());
}

#[test]
fn tree_run_truncated_at_every_byte_never_yields_wrong_data() {
    let root = TempDir::new("crash-tree-truncate");
    let batches = tree_batches();
    let dir = root.join("base");
    let store = TreeStore::open(&dir).unwrap();
    let mut run_of_batch = Vec::new();
    for batch in &batches {
        let before = read_files(&dir);
        commit_trees(&store, batch);
        run_of_batch.push(added(&before, &read_files(&dir)).remove(0));
    }
    drop(store);
    let full = read_files(&dir);
    let scratch = Scratch::new(&root, &full);
    for (victim, name) in run_of_batch.iter().enumerate() {
        let bytes = &full[name];
        let intact: Vec<Vec<Tree>> = batches
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != victim)
            .map(|(_, b)| b.clone())
            .collect();
        for len in every_prefix(bytes.len()) {
            let state = scratch.with(name, &bytes[..len]);
            let (_, recovery) = check_trees(state, false, &intact, &batches[victim..=victim]);
            assert_eq!(recovery.damaged.len(), 1, "{name} cut at {len}");
        }
        scratch.with(name, bytes);
    }
}

#[test]
fn tree_compaction_crash_states() {
    let root = TempDir::new("crash-tree-compact");
    let batches = tree_batches();
    let dir = root.join("base");
    let store = TreeStore::open(&dir).unwrap();
    for batch in &batches {
        commit_trees(&store, batch);
    }
    let before = read_files(&dir);
    assert_eq!(store.compact_all().unwrap().merged_runs, 4);
    drop(store);
    let after = read_files(&dir);
    assert_eq!(after.len(), 1);
    let merged_name = added(&before, &after).remove(0);
    let merged = &after[&merged_name];

    let mut states: Vec<(String, BTreeMap<String, Vec<u8>>)> = Vec::new();
    // Crash while the merged run is being written.
    for len in some_prefixes(merged.len()) {
        states.push((format!("tmp prefix {len}"), with(&before, "tmp-4242-9.run", &merged[..len])));
    }
    // Crash after the rename, before or between the removals of inputs.
    let mut remaining = with(&before, &merged_name, merged);
    states.push(("merged and every input".to_owned(), remaining.clone()));
    for name in before.keys().rev() {
        remaining.remove(name);
        states.push((format!("merged, inputs removed down to {name}"), remaining.clone()));
    }
    for (what, files) in states {
        let state = materialize(&root, &files);
        let (_, recovery) = check_trees(&state, false, &batches, &[]);
        assert!(recovery.damaged.is_empty(), "{what}");
        let (store, _) = check_trees(&state, true, &batches, &[]);
        // Whatever was left over, one compaction ends with one run that
        // holds every tree once.
        store.compact_all().unwrap();
        let stats = store.stats();
        assert_eq!((stats.runs, stats.records), (1, 12), "{what}");
        drop(store);
        let (store, recovery) = check_trees(&state, true, &batches, &[]);
        assert!(recovery.is_clean(), "{what}: {recovery:?}");
        assert_eq!(read_files(&state).len(), 1, "{what}");
        drop(store);
    }
}

// ---------------------------------------------------------------- blobs

type Blob = (Vec<u8>, bool);

fn blob_batches(count: u64) -> Vec<Vec<Blob>> {
    (0..count)
        .map(|b| (0..3u64).map(|i| (synthetic_blob(b * 10 + i, 300), i == 2)).collect())
        .collect()
}

fn commit_blobs(store: &BlobStore, batch: &[Blob]) {
    let mut writer = store.batch().unwrap();
    for (content, lfs) in batch {
        writer.add(&content_id(content, *lfs), content).unwrap();
    }
    writer.commit().unwrap();
}

/// Opens the blob store in `dir` (as a writer or read-only) and checks
/// that it holds exactly `present` and reports `missing` as missing.
fn check_blobs(
    dir: &Path,
    writer: bool,
    present: &[Vec<Blob>],
    missing: &[Vec<Blob>],
) -> (BlobStore, Recovery) {
    let store = if writer { BlobStore::open(dir) } else { BlobStore::open_read_only(dir) }.unwrap();
    let snapshot = store.snapshot();
    assert_blobs_match(
        &snapshot,
        present.iter().flatten().map(|(content, lfs)| (&content[..], *lfs)),
    );
    for (content, lfs) in missing.iter().flatten() {
        assert_blob_missing(&snapshot, &content_id(content, *lfs));
    }
    drop(snapshot);
    let recovery = store.recovery();
    (store, recovery)
}

const MERGE_ALL: CompactOptions =
    CompactOptions { merge_segments_below: u64::MAX, target_segment_bytes: u64::MAX };

#[test]
fn blob_batch_torn_at_every_byte() {
    let root = TempDir::new("crash-blob-batch");
    let batches = blob_batches(4);
    let (acked, last) = batches.split_at(3);

    let base_dir = root.join("base");
    let store = BlobStore::open(&base_dir).unwrap();
    for batch in acked {
        commit_blobs(&store, batch);
    }
    let base = read_files(&base_dir);
    commit_blobs(&store, &last[0]);
    drop(store);
    let full = read_files(&base_dir);
    let new_name = added(&base, &full).remove(0);
    let new_bytes = &full[&new_name];
    assert!(new_bytes.len() > 1000);

    let scratch = Scratch::new(&root, &base);
    for len in every_prefix(new_bytes.len() + 1) {
        let dir = scratch.with("tmp-4242-7.seg", &new_bytes[..len]);
        let (_, recovery) = check_blobs(dir, false, acked, last);
        assert_eq!(recovery.incomplete.len(), 1, "prefix {len}");
        assert!(recovery.damaged.is_empty());
    }
    for len in some_prefixes(new_bytes.len()) {
        let dir = materialize(&root, &with(&base, "tmp-4242-7.seg", &new_bytes[..len]));
        let (store, recovery) = check_blobs(&dir, true, acked, last);
        assert_eq!(recovery.incomplete.len(), 1);
        assert_eq!(read_files(&dir), base, "the writer removed the leftover and nothing else");
        commit_blobs(&store, &last[0]);
        drop(store);
        let (_, recovery) = check_blobs(&dir, true, &batches, &[]);
        assert!(recovery.is_clean());
    }

    let scratch = Scratch::new(&root, &base);
    for len in every_prefix(new_bytes.len()) {
        let dir = scratch.with(&new_name, &new_bytes[..len]);
        let (_, recovery) = check_blobs(dir, false, acked, last);
        assert_eq!(recovery.damaged.len(), 1, "prefix {len}");
    }
    for len in some_prefixes(new_bytes.len() - 1) {
        let dir = materialize(&root, &with(&base, &new_name, &new_bytes[..len]));
        let (store, recovery) = check_blobs(&dir, true, acked, last);
        assert_eq!(recovery.damaged.len(), 1);
        assert!(dir.join(format!("{new_name}.damaged")).exists());
        commit_blobs(&store, &last[0]);
        drop(store);
        let (_, recovery) = check_blobs(&dir, true, &batches, &[]);
        assert!(recovery.is_clean(), "damage is reported once: {recovery:?}");
    }
    let dir = materialize(&root, &full);
    let (_, recovery) = check_blobs(&dir, false, &batches, &[]);
    assert!(recovery.is_clean());
}

#[test]
fn blob_files_truncated_at_every_byte_never_yield_wrong_data() {
    let root = TempDir::new("crash-blob-truncate");
    let batches = blob_batches(4);
    let dir = root.join("base");
    let store = BlobStore::open(&dir).unwrap();
    let mut segment_of_batch = Vec::new();
    for (i, batch) in batches.iter().enumerate() {
        let before = read_files(&dir);
        commit_blobs(&store, batch);
        segment_of_batch.push(added(&before, &read_files(&dir)).remove(0));
        if i == 1 {
            // An index run over the first two segments; the last two stay
            // unindexed, so both lookup paths are exercised.
            assert!(
                store
                    .compact(&CompactOptions { merge_segments_below: 0, ..MERGE_ALL })
                    .unwrap()
                    .index_rebuilt
            );
        }
    }
    drop(store);
    let full = read_files(&dir);
    let index_name = full.keys().find(|name| name.ends_with(".idx")).unwrap().clone();

    let scratch = Scratch::new(&root, &full);
    for (victim, name) in segment_of_batch.iter().enumerate() {
        let bytes = &full[name];
        let intact: Vec<Vec<Blob>> = batches
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != victim)
            .map(|(_, b)| b.clone())
            .collect();
        for len in every_prefix(bytes.len()) {
            let state = scratch.with(name, &bytes[..len]);
            let (_, recovery) = check_blobs(state, false, &intact, &batches[victim..=victim]);
            assert_eq!(recovery.damaged.len(), 1, "{name} cut at {len}");
            // An index run over a segment that is gone cannot be used; the
            // other segment it covered is then read through its own index.
            assert_eq!(recovery.obsolete.len(), usize::from(victim < 2), "{name} cut at {len}");
        }
        scratch.with(name, bytes);
    }
    // The index run holds nothing the segments lack: cut anywhere, it is
    // reported and every blob is still read.
    let bytes = &full[&index_name];
    for len in every_prefix(bytes.len()) {
        let state = scratch.with(&index_name, &bytes[..len]);
        let (_, recovery) = check_blobs(state, false, &batches, &[]);
        assert_eq!(recovery.damaged.len(), 1, "index cut at {len}");
    }
}

#[test]
fn blob_compaction_crash_states() {
    let root = TempDir::new("crash-blob-compact");
    let batches = blob_batches(6);
    let dir = root.join("base");
    let store = BlobStore::open(&dir).unwrap();
    for batch in &batches[..4] {
        commit_blobs(&store, batch);
    }
    // First compaction: four segments and no index run become one segment
    // and one index run.
    let before = read_files(&dir);
    let report = store.compact(&MERGE_ALL).unwrap();
    assert_eq!((report.merged_segments, report.new_segments, report.index_rebuilt), (4, 1, true));
    let after = read_files(&dir);
    assert_eq!(after.len(), 2);
    let new_names = added(&before, &after);
    let segment_name = new_names.iter().find(|n| n.ends_with(".seg")).unwrap().clone();
    let index_name = new_names.iter().find(|n| n.ends_with(".idx")).unwrap().clone();

    let mut states: Vec<(String, BTreeMap<String, Vec<u8>>, usize)> = Vec::new();
    for len in some_prefixes(after[&segment_name].len()) {
        states.push((
            format!("segment tmp prefix {len}"),
            with(&before, "tmp-4242-1.seg", &after[&segment_name][..len]),
            4,
        ));
    }
    // The merged segment has its final name; the index run does not yet.
    let segment_published = with(&before, &segment_name, &after[&segment_name]);
    states.push(("segment published".to_owned(), segment_published.clone(), 4));
    for len in some_prefixes(after[&index_name].len()) {
        states.push((
            format!("index tmp prefix {len}"),
            with(&segment_published, "tmp-4242-2.idx", &after[&index_name][..len]),
            4,
        ));
    }
    // Both published; the inputs are removed one by one.
    let mut remaining = with(&segment_published, &index_name, &after[&index_name]);
    states.push(("both published".to_owned(), remaining.clone(), 4));
    for name in before.keys() {
        remaining.remove(name);
        states.push((format!("inputs removed up to {name}"), remaining.clone(), 4));
    }

    // Second compaction, with an index run to replace: two more batches,
    // then everything is merged again.
    commit_blobs(&store, &batches[4]);
    commit_blobs(&store, &batches[5]);
    let before = read_files(&dir);
    let report = store.compact(&MERGE_ALL).unwrap();
    assert_eq!((report.merged_segments, report.new_segments), (3, 1));
    drop(store);
    let after = read_files(&dir);
    assert_eq!(after.len(), 2);
    let new_names = added(&before, &after);
    let segment2 = new_names.iter().find(|n| n.ends_with(".seg")).unwrap().clone();
    let index2 = new_names.iter().find(|n| n.ends_with(".idx")).unwrap().clone();
    let segment_published = with(&before, &segment2, &after[&segment2]);
    states.push(("second: segment published".to_owned(), segment_published.clone(), 6));
    let mut remaining = with(&segment_published, &index2, &after[&index2]);
    states.push(("second: both published, two index runs".to_owned(), remaining.clone(), 6));
    // The old index run goes first, then the merged segments.
    remaining.remove(&index_name);
    states.push(("second: old index removed".to_owned(), remaining.clone(), 6));
    for name in before.keys().filter(|name| name.ends_with(".seg")) {
        remaining.remove(name);
        states.push((format!("second: inputs removed up to {name}"), remaining.clone(), 6));
    }

    for (what, files, acked) in states {
        let state = materialize(&root, &files);
        let present = &batches[..acked];
        let (_, recovery) = check_blobs(&state, false, present, &[]);
        assert!(recovery.damaged.is_empty(), "{what}");
        let (store, _) = check_blobs(&state, true, present, &[]);
        // Whatever was left over, one compaction ends with one segment
        // that holds every blob once, and one index run.
        store.compact(&MERGE_ALL).unwrap();
        let stats = store.stats();
        assert_eq!((stats.unindexed_segments, stats.frames), (0, 3 * acked as u64), "{what}");
        drop(store);
        let (store, recovery) = check_blobs(&state, true, present, &[]);
        assert!(recovery.is_clean(), "{what}: {recovery:?}");
        assert!(read_files(&state).len() <= 2, "{what}: {:?}", file_names(&state));
        drop(store);
    }

    // Not a crash state, but the same rule: an index run that names a
    // segment that is gone is not used, and says nothing about the rest.
    let mut orphaned = before.clone();
    orphaned.remove(&segment_name);
    let state = materialize(&root, &orphaned);
    let (store, recovery) = check_blobs(&state, true, &batches[4..], &batches[..4]);
    assert_eq!(recovery.obsolete.len(), 1);
    assert!(!state.join(&index_name).exists(), "the writer removed the unusable index run");
    drop(store);
    // A second writer open has nothing left to report.
    assert!(matches!(BlobStore::open(&state), Ok(store) if store.recovery().is_clean()));
}
