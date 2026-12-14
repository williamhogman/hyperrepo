//! Regression tests of the quorum review of 2026-11-22, round 3 (verdict
//! files T25-r3-correctness, T25-r3-evidence and T25-r3-necessity under
//! docs/adr/verdicts), two of the review of its repair
//! (T182-r1-correctness, refutations 2 and 3), and one of the review of
//! ledger row T284 (T284-r1-correctness, refutation 1).
//!
//! A blob held in two segments stays readable whatever a compaction and
//! later damage do, as long as one copy is intact. A commit needs no new
//! descriptor after its rename. And four behaviours that FORMAT.md states
//! and no other suite reached: a tree record must name the oid its index
//! entry has, a blob compaction whose second rename fails, and one writer
//! across processes. (The fourth, the sync of the lock file, is in
//! `tests/sync_order.rs`, which has the hooks for it.) The last test,
//! readers that refresh beside a compacting writer, takes minutes and
//! needs a directory on ext4, so it runs only when asked for.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs::OpenOptions;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use hr_core::{ContentId, Mode, TreeEntry};
use hr_store::{
    BlobCompaction, BlobStore, CompactOptions, RecordError, SegmentInfo, StoreError, TreeStore,
};

use common::{TempDir, Tree, content_id, file_names, git_blob_oid, synthetic_blob, synthetic_tree};

/// Changes one byte of a file in place. A store that has the file mapped
/// sees the new byte.
fn poke(path: &Path, at: u64, mask: u8) {
    let file = OpenOptions::new().read(true).write(true).open(path).unwrap();
    let mut byte = [0u8; 1];
    file.read_exact_at(&mut byte, at).unwrap();
    byte[0] ^= mask;
    file.write_all_at(&byte, at).unwrap();
    file.sync_all().unwrap();
}

/// Where `needle` starts in the file at `path`.
fn offset_in(path: &Path, needle: &[u8]) -> u64 {
    let haystack = std::fs::read(path).unwrap();
    haystack.windows(needle.len()).position(|window| window == needle).unwrap() as u64
}

/// Bytes that zstd does not shrink.
fn incompressible(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn index_only() -> CompactOptions {
    CompactOptions { merge_segments_below: 0, ..CompactOptions::default() }
}

fn commit(store: &BlobStore, content: &[u8]) -> SegmentInfo {
    let mut batch = store.batch().unwrap();
    assert!(batch.add(&content_id(content, false), content).unwrap());
    batch.commit().unwrap().segment.unwrap()
}

/// True if `id` reads as `content` every way a caller reads a blob.
fn reads_everywhere(store: &BlobStore, id: &ContentId, content: &[u8]) -> Result<(), String> {
    let snapshot = store.snapshot();
    let mut out = Vec::new();
    snapshot.get(id, &mut out).map_err(|error| format!("get: {error:?}"))?;
    if out != content {
        return Err("get: OTHER BYTES".to_owned());
    }
    let mut range = vec![0u8; content.len()];
    let read =
        snapshot.read_range(id, 0, &mut range).map_err(|error| format!("read_range: {error:?}"))?;
    if read != content.len() || range != content {
        return Err("read_range: OTHER BYTES".to_owned());
    }
    let frame = snapshot.frame(id).map_err(|error| format!("frame: {error:?}"))?;
    if frame.real_len() != content.len() as u64 {
        return Err("frame: another length".to_owned());
    }
    match snapshot.info(id) {
        Some(info) if info.real_len == content.len() as u64 => Ok(()),
        other => Err(format!("info: {other:?}")),
    }
}

/// The blob every test below holds twice. Forty bytes: stored raw, so
/// the content is found in a segment file as it is.
const SHARED: &[u8; 40] = b"forty bytes of content, stored raw: SHRD";

/// A store in which two batches that were filled side by side both hold
/// [`SHARED`]: segment 1 and segment 2. Each batch also gets `filler`
/// bytes of other content, which decides whether a compaction with the
/// default options merges its segment (under 4 MiB) or keeps it.
fn held_twice(dir: &Path, fillers: [usize; 2]) -> [SegmentInfo; 2] {
    let id = content_id(SHARED, false);
    let store = BlobStore::open(dir).unwrap();
    let mut first = store.batch().unwrap();
    let mut second = store.batch().unwrap();
    assert!(first.add(&id, SHARED).unwrap());
    assert!(second.add(&id, SHARED).unwrap(), "side by side: neither is published yet");
    for (batch, len, seed) in [(&mut first, fillers[0], 11u64), (&mut second, fillers[1], 12)] {
        if len > 0 {
            let filler = incompressible(len, seed);
            assert!(batch.add(&content_id(&filler, false), &filler).unwrap());
        }
    }
    let one = first.commit().unwrap().segment.unwrap();
    let two = second.commit().unwrap().segment.unwrap();
    assert_eq!((one.number, two.number), (1, 2));
    [one, two]
}

/// Flips one bit of the copy of [`SHARED`] in `segment`.
fn damage_copy(segment: &SegmentInfo) {
    poke(&segment.path, offset_in(&segment.path, SHARED) + 5, 0x01);
}

/// Over 4 MiB: a segment with this much filler stays in a compaction with
/// the default options.
const LARGE: usize = 9 << 19;

/// README rule 5 and FORMAT.md, "Blob index run": a compaction never
/// leaves a blob unreadable that was readable before it. A blob is in two
/// segments that both stay, one copy is damaged on disk, and the new
/// index run, which has one slot per key, names the copy in the
/// higher-numbered segment, damaged or not. Where it names the damaged
/// copy, a read finds the intact one through the other segment's footer.
/// Until fix round 3 no read looked there, and the blob then failed with
/// `CorruptFrame` although nothing but the index had changed.
#[test]
fn a_compaction_indexes_the_intact_copy_of_a_blob_held_twice() {
    let id = content_id(SHARED, false);
    // (what is run, filler of segment 1, filler of segment 2, damaged segment)
    let arms: [(&str, usize, usize, usize); 6] = [
        ("tiered, older large, newer small, newer damaged", LARGE, 0, 1),
        ("tiered, older small, newer large, newer damaged", 0, LARGE, 1),
        ("tiered, both large, newer damaged", LARGE, LARGE, 1),
        ("tiered, both large, older damaged", LARGE, LARGE, 0),
        ("full index only, both small, newer damaged", 0, 0, 1),
        ("full index only, both small, older damaged", 0, 0, 0),
    ];
    for (arm, older, newer, damaged) in arms {
        let root = TempDir::new("r3-twice");
        let dir = root.join("blobs");
        let segments = held_twice(&dir, [older, newer]);
        damage_copy(&segments[damaged]);

        let store = BlobStore::open(&dir).unwrap();
        assert!(store.recovery().is_clean(), "[{arm}] {:?}", store.recovery());
        assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "[{arm}] before");
        let report = if arm.starts_with("full") {
            store.compact(&index_only()).unwrap()
        } else {
            store.compact_tiered(&CompactOptions::default()).unwrap()
        };
        assert!(report.index_rebuilt, "[{arm}] {report:?}");
        assert_eq!(report.merged_segments, 0, "[{arm}] both segments stay: {report:?}");
        assert_eq!(report.dropped_damaged, 0, "[{arm}] nothing is lost: {report:?}");
        assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "[{arm}] after: {report:?}");
        assert_eq!(store.stats().unindexed_segments, 0, "[{arm}] the index run answers");
        drop(store);

        let store = BlobStore::open(&dir).unwrap();
        assert!(store.recovery().is_clean(), "[{arm}] {:?}", store.recovery());
        assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "[{arm}] after a reopen");
        // The blob is held: offering it again writes nothing.
        let mut batch = store.batch().unwrap();
        assert!(!batch.add(&id, SHARED).unwrap(), "[{arm}] an intact copy is held");
        assert!(batch.commit().unwrap().segment.is_none(), "[{arm}]");
    }
}

/// The same rule where a merge is part of it. Segments 1 and 2 are large
/// and stay, and the copy in segment 2 is damaged. Segment 3 is small and
/// holds an intact copy; it is merged with segment 4 and its frame is
/// left out, rightly, because segment 1 keeps the blob intact. The new
/// index run names segment 2, and a read finds the copy in segment 1
/// through that segment's footer. Until fix round 3 no read looked there.
#[test]
fn a_merge_does_not_leave_the_index_on_a_damaged_copy() {
    let root = TempDir::new("r3-merge");
    let dir = root.join("blobs");
    let id = content_id(SHARED, false);
    let other = synthetic_blob(41, 300);
    let second = {
        let store = BlobStore::open(&dir).unwrap();
        let mut batches: Vec<_> = (0..3).map(|_| store.batch().unwrap()).collect();
        for batch in &mut batches {
            assert!(batch.add(&id, SHARED).unwrap());
        }
        for (batch, seed) in batches.iter_mut().take(2).zip([21u64, 22]) {
            let filler = incompressible(LARGE, seed);
            assert!(batch.add(&content_id(&filler, false), &filler).unwrap());
        }
        let segments: Vec<SegmentInfo> =
            batches.into_iter().map(|batch| batch.commit().unwrap().segment.unwrap()).collect();
        assert_eq!(commit(&store, &other).number, 4);
        segments[1].clone()
    };
    damage_copy(&second);

    let store = BlobStore::open(&dir).unwrap();
    assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "before");
    let report = store.compact_tiered(&CompactOptions::default()).unwrap();
    let expected = BlobCompaction {
        merged_segments: 2,
        new_segments: 1,
        dropped_duplicates: 1,
        index_rebuilt: true,
        indexed_blobs: 4,
        ..BlobCompaction::default()
    };
    assert_eq!(report, expected);
    assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "after: {report:?}");
    assert_eq!(reads_everywhere(&store, &content_id(&other, false), &other), Ok(()));
    drop(store);
    let store = BlobStore::open(&dir).unwrap();
    assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "after a reopen");
}

/// README rule 5 and FORMAT.md, "Blob index run": where two segments that
/// stay both hold a blob, the index run names the copy in the
/// higher-numbered one, damaged or not. Which copy it names shows in the
/// error of a read that finds every copy damaged: the error names the
/// segment of the first copy the read tried, and that is the named one.
/// Until ledger row T284 a compaction read both copies and named the
/// newest that passed, which no read needed (verdict T182-r1-necessity,
/// refutation 1).
#[test]
fn an_index_run_names_the_newer_copy_of_a_blob_held_twice() {
    let id = content_id(SHARED, false);
    for damaged in [1usize, 0] {
        let root = TempDir::new("r3-newer");
        let dir = root.join("blobs");
        let segments = held_twice(&dir, [LARGE, LARGE]);
        damage_copy(&segments[damaged]);
        let store = BlobStore::open(&dir).unwrap();
        let report = store.compact_tiered(&CompactOptions::default()).unwrap();
        assert!(report.index_rebuilt && report.merged_segments == 0, "{report:?}");
        assert_eq!(store.stats().unindexed_segments, 0, "the index run answers");
        assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "segment {}", damaged + 1);

        // The other copy is damaged too: the read fails, first at the
        // copy the index run names.
        damage_copy(&segments[1 - damaged]);
        let failed = store.get(&id, &mut Vec::new());
        let Err(StoreError::CorruptFrame { path, .. }) = failed else {
            panic!("segment {} was damaged first: {failed:?}", damaged + 1);
        };
        assert_eq!(
            path.file_name(),
            segments[1].path.file_name(),
            "segment {} was damaged first",
            damaged + 1
        );
    }
}

/// FORMAT.md, "Blob compaction": a merge leaves out "a frame whose blob
/// another segment keeps intact". Segments 1 and 2 are large, stay and
/// hold the blob. Segment 3 is small and holds it too, and index run 4
/// covers the three and names the copy in segment 3. The copy in segment
/// 1 or in segment 2 is then damaged, and a full compaction merges
/// segment 3 with segment 5. Whichever of the two is damaged, the other
/// keeps the blob intact, so the frame of segment 3 is left out. While
/// the merge read one of the two copies, the one a binary search of the
/// slots landed on, it copied the frame in one of the two arms: a third
/// stored copy (verdict T284-r1-correctness, refutation 1).
#[test]
fn a_merge_leaves_out_a_frame_that_either_kept_segment_holds_intact() {
    let id = content_id(SHARED, false);
    let other = synthetic_blob(45, 300);
    for damaged in [0usize, 1] {
        let root = TempDir::new("r3-either");
        let dir = root.join("blobs");
        let segments = {
            let store = BlobStore::open(&dir).unwrap();
            let mut batches: Vec<_> = (0..3).map(|_| store.batch().unwrap()).collect();
            for batch in &mut batches {
                assert!(batch.add(&id, SHARED).unwrap());
            }
            for (batch, seed) in batches.iter_mut().take(2).zip([23u64, 24]) {
                let filler = incompressible(LARGE, seed);
                assert!(batch.add(&content_id(&filler, false), &filler).unwrap());
            }
            let segments: Vec<SegmentInfo> =
                batches.into_iter().map(|batch| batch.commit().unwrap().segment.unwrap()).collect();
            assert!(store.compact(&index_only()).unwrap().index_rebuilt);
            assert_eq!(commit(&store, &other).number, 5);
            segments
        };
        damage_copy(&segments[damaged]);

        let store = BlobStore::open(&dir).unwrap();
        assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "before");
        let report = store.compact(&CompactOptions::default()).unwrap();
        let expected = BlobCompaction {
            merged_segments: 2,
            new_segments: 1,
            dropped_duplicates: 1,
            merged_index_runs: 1,
            index_rebuilt: true,
            indexed_blobs: 4,
            ..BlobCompaction::default()
        };
        assert_eq!(report, expected, "segment {} damaged", damaged + 1);
        assert_eq!(
            file_names(&dir),
            ["0000000001.seg", "0000000002.seg", "0000000006.seg", "0000000007.idx"]
        );
        assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "segment {}", damaged + 1);
    }
}

/// README rule 5: a compaction reports every copy it dropped as damaged
/// (`dropped_damaged`, which hr-ingest and hr-fetch read to learn of
/// damage). Two small segments hold the blob and are merged; one copy is
/// damaged. Until fix round 3 a damaged copy in the newer segment was
/// counted as a duplicate, unread, because the intact copy of the older
/// segment had been copied before it.
#[test]
fn a_merge_reports_a_damaged_copy_and_keeps_the_intact_one() {
    let id = content_id(SHARED, false);
    for damaged in [0usize, 1] {
        let root = TempDir::new("r3-report");
        let dir = root.join("blobs");
        let segments = held_twice(&dir, [0, 0]);
        damage_copy(&segments[damaged]);
        let store = BlobStore::open(&dir).unwrap();
        let report = store.compact_tiered(&CompactOptions::default()).unwrap();
        let expected = BlobCompaction {
            merged_segments: 2,
            new_segments: 1,
            dropped_damaged: 1,
            index_rebuilt: true,
            indexed_blobs: 1,
            ..BlobCompaction::default()
        };
        assert_eq!(report, expected, "segment {} damaged", damaged + 1);
        assert_eq!(file_names(&dir), ["0000000003.seg", "0000000004.idx"]);
        assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "segment {}", damaged + 1);
        assert_eq!(store.snapshot().verify(1).unwrap(), 1);
    }
    // The control: with both copies damaged the blob is gone and the
    // report says so, as before.
    let root = TempDir::new("r3-report-lost");
    let dir = root.join("blobs");
    let segments = held_twice(&dir, [0, 0]);
    damage_copy(&segments[0]);
    damage_copy(&segments[1]);
    let store = BlobStore::open(&dir).unwrap();
    let report = store.compact_tiered(&CompactOptions::default()).unwrap();
    assert_eq!((report.dropped_damaged, report.dropped_duplicates), (2, 0), "{report:?}");
    assert!(!store.contains(&id), "missing, not corrupt: a fetch repairs it");
}

/// README rule 5: "a compaction never makes unreadable what was
/// readable". Segment 1 is large and stays, and its copy is damaged.
/// Segment 2 is small and holds the only intact copy; it is merged with
/// segment 3, which holds no copy. A copy that stays is a reason to
/// leave a merged frame out only where it was read and passed; the copy
/// in segment 1 fails its check, so the frame of segment 2 is copied
/// into the new segment. With the slot of segment 1 taken as an intact
/// copy, unread, the frame was dropped as a duplicate and the blob read
/// as `CorruptFrame`, and no test failed (verdict T182-r1-correctness,
/// refutation 2).
#[test]
fn a_merge_copies_the_only_intact_copy_when_the_copy_that_stays_is_damaged() {
    let root = TempDir::new("r3-only");
    let dir = root.join("blobs");
    let id = content_id(SHARED, false);
    let other = synthetic_blob(43, 300);
    let segments = held_twice(&dir, [LARGE, 0]);
    {
        let store = BlobStore::open(&dir).unwrap();
        assert_eq!(commit(&store, &other).number, 3);
    }
    damage_copy(&segments[0]);

    let store = BlobStore::open(&dir).unwrap();
    assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "before");
    let report = store.compact_tiered(&CompactOptions::default()).unwrap();
    assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "after: {report:?}");
    let expected = BlobCompaction {
        merged_segments: 2,
        new_segments: 1,
        index_rebuilt: true,
        indexed_blobs: 3,
        ..BlobCompaction::default()
    };
    assert_eq!(report, expected);
    assert_eq!(file_names(&dir), ["0000000001.seg", "0000000004.seg", "0000000005.idx"]);
    assert_eq!(reads_everywhere(&store, &content_id(&other, false), &other), Ok(()));
    drop(store);
    let store = BlobStore::open(&dir).unwrap();
    assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()), "after a reopen");
}

/// FORMAT.md, "What is verified, and when": "readers fall through from
/// the damaged copy to the intact one". Both copies are intact when the
/// compaction writes the index run, which names one of them; that copy
/// is damaged afterwards, under the open store. The other copy has no
/// slot in any index run, and a read must find it all the same. Until
/// fix round 3 the read failed with `CorruptFrame`.
#[test]
fn a_reader_reaches_the_intact_copy_that_no_index_run_names() {
    let root = TempDir::new("r3-fall");
    let dir = root.join("blobs");
    let id = content_id(SHARED, false);
    let segments = held_twice(&dir, [LARGE, LARGE]);
    let store = BlobStore::open(&dir).unwrap();
    let report = store.compact_tiered(&CompactOptions::default()).unwrap();
    assert!(report.index_rebuilt && report.merged_segments == 0, "{report:?}");
    assert_eq!(store.stats().unindexed_segments, 0);
    assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()));

    for damaged in [1usize, 0] {
        damage_copy(&segments[damaged]);
        assert_eq!(
            reads_everywhere(&store, &id, SHARED),
            Ok(()),
            "the copy in segment {} is damaged, the other is intact",
            damaged + 1
        );
        // Held, so offering it again writes nothing.
        let mut batch = store.batch().unwrap();
        assert!(!batch.add(&id, SHARED).unwrap());
        drop(batch);
        // The bit goes back: `damage_copy` finds the content by its
        // bytes, so the copy is restored by hand.
        let mut changed = *SHARED;
        changed[5] ^= 0x01;
        poke(&segments[damaged].path, offset_in(&segments[damaged].path, &changed) + 5, 0x01);
    }

    // Both copies damaged: the typed error, never other bytes, and the
    // blob no longer counts as held.
    damage_copy(&segments[0]);
    damage_copy(&segments[1]);
    let mut out = vec![1, 2, 3];
    let failed = store.get(&id, &mut out);
    assert!(matches!(failed, Err(StoreError::CorruptFrame { .. })), "{failed:?}");
    assert!(out.is_empty());
    assert!(store.snapshot().info(&id).is_none() && store.contains(&id));
    let mut batch = store.batch().unwrap();
    assert!(batch.add(&id, SHARED).unwrap(), "the repair is taken");
    batch.commit().unwrap();
    assert_eq!(reads_everywhere(&store, &id, SHARED), Ok(()));
}

fn set_mode(dir: &Path, mode: u32) {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// README rule 11 and FORMAT.md, "When a step fails": after the rename
/// only the directory sync is left, and it must not need anything the
/// process may be out of. Until fix round 3 every directory sync opened
/// the directory anew, so a process out of descriptors failed after the
/// rename and the writer stopped for good (`Unsynced`).
///
/// Shown without a race: the store directory loses its read bit, which
/// leaves creating, opening by name, renaming and removing allowed and
/// refuses only an open of the directory itself.
#[test]
fn a_commit_opens_nothing_after_its_rename() {
    let root = TempDir::new("r3-handle");
    let (tree_dir, blob_dir) = (root.join("trees"), root.join("blobs"));
    let trees = TreeStore::open(&tree_dir).unwrap();
    let blobs = BlobStore::open(&blob_dir).unwrap();
    let commit_tree = |seed: u64| {
        let mut batch = trees.batch()?;
        batch.add(&synthetic_tree(seed, 8).record())?;
        batch.commit()
    };
    let commit_blob = |seed: u64| {
        let content = synthetic_blob(seed, 600);
        let mut batch = blobs.batch()?;
        batch.add(&content_id(&content, false), &content)?;
        batch.commit()
    };
    commit_tree(1).unwrap();
    commit_blob(1).unwrap();

    set_mode(&tree_dir, 0o300);
    set_mode(&blob_dir, 0o300);
    let refused = std::fs::File::open(&tree_dir).is_err();
    let results = (
        commit_tree(2).map(drop),
        commit_blob(2).map(drop),
        trees.compact_all().map(drop),
        blobs.compact(&index_only()).map(drop),
    );
    set_mode(&tree_dir, 0o755);
    set_mode(&blob_dir, 0o755);
    if !refused {
        // A user that opens a directory without its read bit (root) does
        // not meet the condition; say so instead of passing for nothing.
        println!("NOT RUN: this user can open a directory of mode 0300");
        return;
    }
    assert!(matches!(results, (Ok(()), Ok(()), Ok(()), Ok(()))), "{results:?}");
    assert!(trees.batch().is_ok() && blobs.batch().is_ok(), "the writers go on");
    drop((trees, blobs));
    let trees = TreeStore::open(&tree_dir).unwrap();
    let blobs = BlobStore::open(&blob_dir).unwrap();
    assert!(trees.recovery().is_clean() && blobs.recovery().is_clean());
    assert_eq!((trees.stats().records, blobs.stats().frames), (2, 2));
}

/// FORMAT.md, "What is verified, and when": "A tree record names the oid
/// the index entry has | On every read". The index of a run is checked
/// when the run is opened. Here two index entries of an open run
/// exchange their record offsets under the mapping, after both records
/// were read once. Both records still pass their checksums; only the
/// comparison of the record's oid with the index key stands between a
/// reader and the other tree's entries.
#[test]
fn an_index_entry_that_points_at_another_record_is_refused() {
    let root = TempDir::new("r3-key");
    let dir = root.join("trees");
    let blob = git_blob_oid(b"x");
    let a = Tree::new(vec![TreeEntry::new(b"aaaa", Mode::Regular, blob, 5, None).unwrap()]);
    let b = Tree::new(vec![TreeEntry::new(b"bbbb", Mode::Regular, blob, 6, None).unwrap()]);
    assert_eq!(a.record().len(), b.record().len());
    let store = TreeStore::open(&dir).unwrap();
    let mut batch = store.batch().unwrap();
    assert!(batch.add(&a.record()).unwrap() && batch.add(&b.record()).unwrap());
    let run = batch.commit().unwrap().run.unwrap();
    let path = dir.join(format!("{run:010}.run"));
    for tree in [&a, &b] {
        assert_eq!(store.snapshot().get(&tree.oid).unwrap().as_bytes(), &tree.record()[..]);
    }

    // Header 64 bytes, fanout 1,032 bytes, then two entries of 32 bytes;
    // the record offset is the last 8 bytes of an entry.
    let index = 64 + 1032u64;
    let file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
    let (mut first, mut second) = ([0u8; 8], [0u8; 8]);
    file.read_exact_at(&mut first, index + 24).unwrap();
    file.read_exact_at(&mut second, index + 32 + 24).unwrap();
    assert_ne!(first, second);
    file.write_all_at(&second, index + 24).unwrap();
    file.write_all_at(&first, index + 32 + 24).unwrap();
    file.sync_all().unwrap();

    let snapshot = store.snapshot();
    for (tree, name) in [(&a, &b"aaaa"[..]), (&b, &b"bbbb"[..])] {
        let reads = [
            ("get", snapshot.get(&tree.oid).map(drop)),
            ("lookup", snapshot.lookup(&tree.oid, name).map(drop)),
            ("lookup_position", snapshot.lookup_position(&tree.oid, name).map(drop)),
        ];
        for (what, result) in reads {
            assert!(
                matches!(
                    &result,
                    Err(StoreError::CorruptRecord { tree: named, error: RecordError::Key, .. })
                        if *named == tree.oid
                ),
                "{what} of {} after the exchange: {result:?}",
                tree.oid
            );
        }
    }
    let mut unreadable = snapshot.unreadable();
    unreadable.sort();
    let mut both = vec![a.oid, b.oid];
    both.sort();
    assert_eq!(unreadable, both);
}

/// [`reads_everywhere`] for content addressed as a git blob.
fn reads(store: &BlobStore, content: &[u8]) -> Result<(), String> {
    reads_everywhere(store, &content_id(content, false), content)
}

/// FORMAT.md, "Blob compaction": "A compaction whose rename fails after
/// it renamed some of its new segments leaves those under their final
/// names". The unit test of `src/blob/mod.rs` fails the first rename;
/// here the second one fails, the index run's, because a directory has
/// the name it is to get. The handle reads what it read before, the new
/// segment keeps its final name and holds only copies, no temporary file
/// is left, and the next open finds a sound store.
#[test]
fn a_compaction_whose_second_rename_fails_leaves_duplicates_only() {
    let root = TempDir::new("r3-partial");
    let dir = root.join("blobs");
    let blobs: Vec<Vec<u8>> = (21..=23).map(|seed| synthetic_blob(seed, 600)).collect();
    let store = BlobStore::open(&dir).unwrap();
    commit(&store, &blobs[0]);
    assert!(store.compact(&index_only()).unwrap().index_rebuilt);
    commit(&store, &blobs[1]);
    assert_eq!(file_names(&dir), ["0000000001.seg", "0000000002.idx", "0000000003.seg"]);
    // The merged segment gets number 4 and the index run number 5.
    let in_the_way = dir.join("0000000005.idx");
    std::fs::create_dir(&in_the_way).unwrap();
    let merge_all = CompactOptions { merge_segments_below: u64::MAX, ..CompactOptions::default() };
    let failed = store.compact(&merge_all);
    assert!(matches!(failed, Err(StoreError::Io { op: "rename into place", .. })), "{failed:?}");
    assert_eq!(
        file_names(&dir),
        ["0000000001.seg", "0000000002.idx", "0000000003.seg", "0000000004.seg", "0000000005.idx"],
        "the new segment has its final name; no temporary file is left"
    );
    let stats = store.stats();
    assert_eq!((stats.segments, stats.index_runs, stats.frames), (2, 1, 2), "as before");
    assert_eq!((reads(&store, &blobs[0]), reads(&store, &blobs[1])), (Ok(()), Ok(())));
    // The writer goes on.
    commit(&store, &blobs[2]);
    drop(store);
    std::fs::remove_dir(&in_the_way).unwrap();
    let store = BlobStore::open(&dir).unwrap();
    assert!(store.recovery().is_clean(), "{:?}", store.recovery());
    for content in &blobs {
        assert_eq!(reads(&store, content), Ok(()));
    }
    // Segment 4 holds copies of the two blobs of segments 1 and 3.
    assert_eq!(store.snapshot().verify(1).unwrap(), 5);
}

/// Environment variable that turns [`one_writer_child`] from a test that
/// does nothing into the second process of the test after it.
const CHILD_DIR: &str = "HR_STORE_REVIEW_R3_CHILD_DIR";

/// The second process of [`a_second_process_cannot_open_a_store_for_writing`]:
/// it tries each open and prints what it got.
#[test]
fn one_writer_child() {
    let Ok(dir) = std::env::var(CHILD_DIR) else { return };
    let dir = PathBuf::from(dir);
    let label = |result: Result<(), StoreError>| match result {
        Ok(()) => "Ok".to_owned(),
        Err(StoreError::Locked { .. }) => "Locked".to_owned(),
        Err(other) => format!("{other:?}"),
    };
    println!("CHILD tree writer -> {}", label(TreeStore::open(&dir.join("trees")).map(drop)));
    println!("CHILD blob writer -> {}", label(BlobStore::open(&dir.join("blobs")).map(drop)));
    println!(
        "CHILD tree reader -> {:?}",
        TreeStore::open_read_only(&dir.join("trees")).map(|store| store.stats().records)
    );
    println!(
        "CHILD blob reader -> {:?}",
        BlobStore::open_read_only(&dir.join("blobs")).map(|store| store.stats().frames)
    );
}

/// Runs this test binary again as a second process that tries to open
/// the stores under `dir`, and returns the lines it printed.
fn child(dir: &Path) -> Vec<String> {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "one_writer_child", "--nocapture", "--test-threads=1"])
        .env(CHILD_DIR, dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.find("CHILD").map(|at| line[at..].to_owned()))
        .collect()
}

/// FORMAT.md, "One writer", and README rule 7: one process writes, any
/// number read. `tests/basic.rs` opens twice in one process; the lock is
/// between processes, so here the second open is in another one.
#[test]
fn a_second_process_cannot_open_a_store_for_writing() {
    let root = TempDir::new("r3-process");
    let trees = TreeStore::open(&root.join("trees")).unwrap();
    let blobs = BlobStore::open(&root.join("blobs")).unwrap();
    let mut batch = trees.batch().unwrap();
    batch.add(&synthetic_tree(1, 3).record()).unwrap();
    batch.commit().unwrap();
    commit(&blobs, &synthetic_blob(31, 300));
    let held = child(root.path());
    drop(trees);
    drop(blobs);
    let free = child(root.path());
    assert_eq!(
        held,
        [
            "CHILD tree writer -> Locked",
            "CHILD blob writer -> Locked",
            "CHILD tree reader -> Ok(1)",
            "CHILD blob reader -> Ok(1)"
        ],
        "while this process holds both stores open for writing"
    );
    assert_eq!(
        free,
        [
            "CHILD tree writer -> Ok",
            "CHILD blob writer -> Ok",
            "CHILD tree reader -> Ok(1)",
            "CHILD blob reader -> Ok(1)"
        ],
        "after this process closed them"
    );
}

fn knob(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
}

/// README rules 4 and 7: one process writes, any number read, and a read
/// returns `Missing` only for an id the store does not hold. Every blob
/// that was acknowledged before a `refresh` began must be in the
/// refreshed reader.
///
/// A reader finds the files by listing the directory. A listing that the
/// kernel hands out in several calls can miss both a segment that a
/// compaction renamed in behind its position and the segments that the
/// compaction removed ahead of it; nothing fails then, and until fix
/// round 3 the reader came back without the blobs of those segments
/// (refutation 2 of T25-r1-correctness, run again in round 3). It needs
/// a directory of more than several hundred names on a file system that
/// lists in hash order, such as ext4: set `HR_STORE_RACE_DIR` to a
/// directory there. On tmpfs the old listing does not fail either.
///
/// Knobs: `HR_STORE_RACE_BIG` (segments every compaction keeps),
/// `HR_STORE_RACE_READERS`, `HR_STORE_RACE_SECS`, `HR_STORE_RACE_PAUSE_MS`
/// (the writer's rest around each compaction).
#[test]
#[ignore = "long: run alone, with HR_STORE_RACE_DIR set to a directory on ext4"]
fn refreshing_readers_never_miss_an_acknowledged_blob() {
    let base = std::env::var("HR_STORE_RACE_DIR").expect("set HR_STORE_RACE_DIR");
    let dir = PathBuf::from(base).join(format!("race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let big = knob("HR_STORE_RACE_BIG", 4000);
    let readers = knob("HR_STORE_RACE_READERS", 4);
    let secs = knob("HR_STORE_RACE_SECS", 60);
    let pause = Duration::from_millis(knob("HR_STORE_RACE_PAUSE_MS", 40) as u64);
    // Segments of 2 KiB and more stay as they are; smaller ones are
    // merged. (With the default options the same holds at 4 MiB.)
    let options = CompactOptions { merge_segments_below: 2048, target_segment_bytes: 1 << 20 };

    let store = BlobStore::open(&dir).unwrap();
    for i in 0..big {
        let mut content = format!("big {i}:").into_bytes();
        content.extend_from_slice(&incompressible(2048, i as u64 + 1));
        commit(&store, &content);
    }
    let first = store.compact(&options).unwrap();
    assert_eq!(first.merged_segments, 0, "the large segments must stay: {first:?}");

    let acked: Mutex<Vec<ContentId>> = Mutex::new(Vec::new());
    let acked_count = AtomicUsize::new(0);
    let done = AtomicBool::new(false);
    let (refreshes, busy, misses, checks) =
        (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    let notes: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let (mut merges, mut loops) = (0usize, 0usize);

    std::thread::scope(|scope| {
        for reader_number in 0..readers {
            let (store, dir, acked, acked_count, done) =
                (&store, &dir, &acked, &acked_count, &done);
            let (refreshes, busy, misses, checks, notes) =
                (&refreshes, &busy, &misses, &checks, &notes);
            scope.spawn(move || {
                let reader = loop {
                    match BlobStore::open_read_only(dir) {
                        Ok(reader) => break reader,
                        Err(StoreError::Busy { .. }) => {}
                        Err(error) => panic!("reader {reader_number} cannot open: {error}"),
                    }
                };
                while !done.load(Ordering::Acquire) {
                    // Everything below this count was acknowledged before
                    // the refresh starts.
                    let limit = acked_count.load(Ordering::Acquire);
                    match reader.refresh() {
                        Ok(()) => {}
                        Err(StoreError::Busy { .. }) => {
                            busy.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        Err(error) => panic!("reader {reader_number} cannot refresh: {error}"),
                    }
                    refreshes.fetch_add(1, Ordering::Relaxed);
                    let recent: Vec<(usize, ContentId)> = {
                        let all = acked.lock().unwrap();
                        (limit.saturating_sub(24)..limit).map(|at| (at, all[at])).collect()
                    };
                    let snapshot = reader.snapshot();
                    for (at, id) in &recent {
                        checks.fetch_add(1, Ordering::Relaxed);
                        if snapshot.contains(id) {
                            continue;
                        }
                        if misses.fetch_add(1, Ordering::Relaxed) < 6 {
                            let stats = snapshot.stats();
                            let again = reader.refresh().is_ok() && reader.contains(id);
                            notes.lock().unwrap().push(format!(
                                "reader {reader_number} after a refresh: blob {at} of {limit} \
                                 acknowledged is not in the reader's store ({} segments, {} index \
                                 runs, {} unindexed); the writer holds it: {}; found after one \
                                 more refresh: {again}",
                                stats.segments,
                                stats.index_runs,
                                stats.unindexed_segments,
                                store.contains(id)
                            ));
                        }
                    }
                }
            });
        }

        let start = Instant::now();
        let mut n = 0u64;
        while start.elapsed() < Duration::from_secs(secs as u64) {
            for _ in 0..2 {
                let content = format!("tiny {n}").into_bytes();
                n += 1;
                commit(&store, &content);
                acked.lock().unwrap().push(content_id(&content, false));
                acked_count.fetch_add(1, Ordering::Release);
            }
            std::thread::sleep(pause);
            let report = store.compact_tiered(&options).unwrap();
            merges += usize::from(report.merged_segments > 0);
            loops += 1;
            std::thread::sleep(pause);
        }
        done.store(true, Ordering::Release);
    });

    let entries = file_names(&dir).len();
    let missed = misses.load(Ordering::Relaxed);
    println!(
        "RACE: directory entries {entries}, writer loops {loops}, compactions that merged \
         {merges}, acknowledged {}, refreshes {}, Busy {}, checks {}, MISSES {missed}",
        acked_count.load(Ordering::Relaxed),
        refreshes.load(Ordering::Relaxed),
        busy.load(Ordering::Relaxed),
        checks.load(Ordering::Relaxed),
    );
    for note in notes.lock().unwrap().iter() {
        println!("RACE: {note}");
    }
    drop(store);
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(merges > 0 && refreshes.load(Ordering::Relaxed) > 0, "the race was not run");
    assert_eq!(missed, 0, "a refreshed reader reported acknowledged blobs as missing");
}
