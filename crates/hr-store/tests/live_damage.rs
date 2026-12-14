//! Damage that appears while a store is open, and indexes that state
//! something their frames do not.
//!
//! `tests/corrupt.rs` damages a file and then opens the store, so every
//! read there is the first read of its record and every index is checked
//! by the open. These tests cover what that leaves out. A store is opened
//! and read, a byte of a file then changes in place (the way a bad block
//! shows up under a mapping that is already there), and the same open
//! store is read again. The rule is the one of `corrupt.rs`: the right
//! bytes or a typed error, never other bytes, and inserting the damaged
//! thing again repairs it.
//!
//! Regression tests of the quorum review of 2026-11-22 (verdict files
//! T25-r2-correctness and T25-r2-evidence under docs/adr/verdicts).

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;
use std::path::Path;

use hr_core::{Mode, TreeEntry};
use hr_store::{BlobStore, CompactOptions, FrameError, RecordError, StoreError, TreeStore};
use xxhash_rust::xxh3::xxh3_64;

use common::{TempDir, Tree, content_id, file_names, git_blob_oid, synthetic_blob, synthetic_tree};

/// Sizes of the fixed parts of the files, from FORMAT.md.
const RECORD_HEADER_LEN: u64 = 40;
const ENTRY_HEADER_LEN: u64 = 40;
const FANOUT_LEN: u64 = 1032;
const SLOT_LEN: u64 = 64;
const INDEX_HEADER_LEN: u64 = 64;
const SEGMENT_TRAILER_LEN: u64 = 64;

/// Changes one byte of a file in place. A store that has the file mapped
/// sees the new byte: the mapping and the write share the page cache.
fn poke(path: &Path, at: u64, mask: u8) {
    let file = OpenOptions::new().read(true).write(true).open(path).unwrap();
    let mut byte = [0u8; 1];
    file.read_exact_at(&mut byte, at).unwrap();
    byte[0] ^= mask;
    file.write_all_at(&byte, at).unwrap();
    file.sync_all().unwrap();
}

fn find(haystack: &[u8], needle: &[u8]) -> u64 {
    haystack.windows(needle.len()).position(|window| window == needle).unwrap() as u64
}

fn index_only() -> CompactOptions {
    CompactOptions { merge_segments_below: 0, ..CompactOptions::default() }
}

/// A tree record that changes after its first read is an error on the
/// next read, by every way to read it, and the record can be inserted
/// again. Until 2026-11-22 a record was checked on its first read in a
/// process only: the changed size, mode, oid or name was handed out as
/// the tree, `unreadable` listed nothing, and the repair was refused
/// with `Conflict`.
#[test]
fn a_record_damaged_after_its_first_read_is_an_error_and_is_repaired() {
    // The field of the first entry that changes, and its offset in the
    // entry header; the name is the first byte of the names area.
    for (arm, offset) in [
        ("size", RECORD_HEADER_LEN),
        ("mode", RECORD_HEADER_LEN + 14),
        ("oid", RECORD_HEADER_LEN + 16),
        ("name", RECORD_HEADER_LEN + 2 * ENTRY_HEADER_LEN),
    ] {
        let root = TempDir::new(&format!("live-record-{arm}"));
        let dir = root.join("trees");
        let tree = Tree::new(vec![
            TreeEntry::new(b"build.sh", Mode::Regular, git_blob_oid(b"echo hi\n"), 8, None)
                .unwrap(),
            TreeEntry::new(b"notes.txt", Mode::Regular, git_blob_oid(b"hello\n"), 6, None).unwrap(),
        ]);
        let record = tree.record();
        let store = TreeStore::open(&dir).unwrap();
        let mut batch = store.batch().unwrap();
        assert!(batch.add(&record).unwrap());
        let run = batch.commit().unwrap().run.unwrap();
        let path = dir.join(format!("{run:010}.run"));

        // The first read, and a second one of the intact record.
        let first = store.snapshot().lookup(&tree.oid, b"build.sh").unwrap().unwrap().to_owned();
        assert_eq!(first, tree.entries[0]);
        let again = store.snapshot().lookup(&tree.oid, b"build.sh").unwrap().unwrap().to_owned();
        assert_eq!(again, first);

        let at = find(&std::fs::read(&path).unwrap(), &record);
        poke(&path, at + offset, 0x01);

        // The same store, a new snapshot: every read is the typed error.
        let snapshot = store.snapshot();
        let reads = [
            ("get", snapshot.get(&tree.oid).map(drop)),
            ("lookup", snapshot.lookup(&tree.oid, b"build.sh").map(drop)),
            ("lookup of the other entry", snapshot.lookup(&tree.oid, b"notes.txt").map(drop)),
            ("lookup_position", snapshot.lookup_position(&tree.oid, b"build.sh").map(drop)),
        ];
        for (what, result) in reads {
            assert!(
                matches!(
                    &result,
                    Err(StoreError::CorruptRecord { tree: named, error: RecordError::Checksum, .. })
                        if *named == tree.oid
                ),
                "[{arm}] {what} after the damage: {result:?}"
            );
        }
        assert!(snapshot.contains(&tree.oid), "[{arm}] the index still names it");
        assert_eq!(snapshot.unreadable(), [tree.oid], "[{arm}] the health check finds it");
        assert!(snapshot.verify().is_err());
        drop(snapshot);

        // The repair FORMAT.md names: the damaged copy is not held, so the
        // record goes in again, into a newer run.
        let mut batch = store.batch().unwrap();
        assert!(batch.add(&record).unwrap(), "[{arm}] the record is offered again");
        assert_eq!(batch.commit().unwrap().records, 1);
        let snapshot = store.snapshot();
        let repaired = snapshot.lookup(&tree.oid, b"build.sh").unwrap().unwrap().to_owned();
        assert_eq!(repaired, first, "[{arm}]");
        assert!(snapshot.unreadable().is_empty(), "[{arm}] an intact copy answers");
        drop(snapshot);
        // Now it is held: the same record is a duplicate, another one a
        // conflict.
        let mut batch = store.batch().unwrap();
        assert!(!batch.add(&record).unwrap());
        drop(batch);
        let report = store.compact_all().unwrap();
        assert_eq!((report.records, report.dropped_damaged, report.lost_trees), (1, 1, 0));
    }
}

/// `TreeSnapshot::unreadable` lists exactly the trees that no run can
/// read: one whose only copy is damaged, and not one that has an intact
/// copy in another run.
#[test]
fn unreadable_lists_the_trees_no_run_can_read() {
    let root = TempDir::new("live-unreadable");
    let dir = root.join("trees");
    let trees: Vec<Tree> = (1..=4).map(|seed| synthetic_tree(seed, 5)).collect();
    let store = TreeStore::open(&dir).unwrap();
    let mut batch = store.batch().unwrap();
    for tree in &trees {
        batch.add(&tree.record()).unwrap();
    }
    let run = batch.commit().unwrap().run.unwrap();
    assert!(store.snapshot().unreadable().is_empty(), "a healthy store lists nothing");
    drop(store);

    // Two records are damaged on disk, between two opens.
    let path = dir.join(format!("{run:010}.run"));
    let bytes = std::fs::read(&path).unwrap();
    for tree in &trees[..2] {
        poke(&path, find(&bytes, &tree.record()) + RECORD_HEADER_LEN + 3, 0x10);
    }
    let store = TreeStore::open(&dir).unwrap();
    assert!(store.recovery().is_clean(), "damage inside a record is not file damage");
    let mut listed = store.snapshot().unreadable();
    listed.sort_unstable();
    let mut expected = vec![trees[0].oid, trees[1].oid];
    expected.sort_unstable();
    assert_eq!(listed, expected);

    // One of the two gets an intact copy in a newer run.
    let mut batch = store.batch().unwrap();
    assert!(batch.add(&trees[0].record()).unwrap());
    batch.commit().unwrap();
    assert_eq!(store.snapshot().unreadable(), [trees[1].oid]);
    assert!(store.snapshot().get(&trees[0].oid).is_ok());
    assert!(store.snapshot().get(&trees[1].oid).unwrap_err().is_corrupt());
    // A merge drops the damaged copies; the tree without an intact copy
    // is then missing, not unreadable.
    let report = store.compact_all().unwrap();
    assert_eq!((report.dropped_damaged, report.lost_trees), (2, 1));
    assert!(store.snapshot().unreadable().is_empty());
    assert!(store.snapshot().get(&trees[1].oid).unwrap_err().is_missing());
}

/// A length is handed out only from a frame that passed its checksum.
/// The index of a segment and an index run are checked when their file is
/// opened; a length that changes in one of them afterwards must not come
/// out of `info`, because a caller (ingest) writes it into tree records
/// as a file size. Until 2026-11-22 `info` answered from the slot alone.
#[test]
fn a_length_is_never_handed_out_from_an_index_alone() {
    let root = TempDir::new("live-info");
    let dir = root.join("blobs");
    let content = synthetic_blob(41, 1000);
    let id = content_id(&content, false);
    let real = content.len() as u64;
    let store = BlobStore::open(&dir).unwrap();
    let mut batch = store.batch().unwrap();
    assert!(batch.add(&id, &content).unwrap());
    let segment = batch.commit().unwrap().segment.unwrap();
    assert_eq!(store.snapshot().info(&id).unwrap().real_len, real);
    let mut out = Vec::new();

    let expect_refused = |what: &str, out: &mut Vec<u8>| {
        let snapshot = store.snapshot();
        assert_eq!(snapshot.info(&id), None, "{what}: no length from a slot the frame denies");
        assert!(snapshot.contains(&id), "{what}: the index still names it");
        let read = snapshot.get(&id, out);
        assert!(
            matches!(&read, Err(StoreError::CorruptFrame { error: FrameError::Mismatch, .. })),
            "{what}: {read:?}"
        );
    };

    // The slot in the segment's own footer: the file ends with one slot
    // and the trailer, and the content length is the slot's last field.
    let in_footer = segment.file_bytes - SEGMENT_TRAILER_LEN - 8;
    poke(&segment.path, in_footer, 0x10);
    expect_refused("segment footer", &mut out);
    poke(&segment.path, in_footer, 0x10);
    assert_eq!(store.snapshot().info(&id).unwrap().real_len, real);

    // The slot in an index run: header, one covered segment padded to 8
    // bytes, fanout, one slot.
    assert!(store.compact(&index_only()).unwrap().index_rebuilt);
    let index = dir.join(file_names(&dir).into_iter().find(|name| name.ends_with(".idx")).unwrap());
    assert_eq!(std::fs::metadata(&index).unwrap().len(), INDEX_HEADER_LEN + 8 + FANOUT_LEN + 64);
    assert_eq!(store.snapshot().info(&id).unwrap().real_len, real);
    poke(&index, INDEX_HEADER_LEN + 8 + FANOUT_LEN + 56, 0x10);
    expect_refused("index run", &mut out);

    // The blob is not held, so it goes in again, and its length comes
    // from the new frame.
    let mut batch = store.batch().unwrap();
    assert!(batch.add(&id, &content).unwrap(), "a blob no frame vouches for is offered again");
    batch.commit().unwrap();
    let info = store.snapshot().info(&id).unwrap();
    assert_eq!((info.real_len, info.chunked), (real, false));
    store.snapshot().get(&id, &mut out).unwrap();
    assert_eq!(out, content);
}

/// The comparison of a frame with its slot is the only check between an
/// index run that passes every checksum and names the wrong place, and
/// another blob's bytes. Two blobs of equal length are stored raw; the
/// offsets of their two slots are exchanged in the index run and both
/// checksums of the run are computed again. Every read is refused, and
/// neither blob is handed out under the other's id.
#[test]
fn a_slot_that_points_at_another_blobs_frame_is_refused() {
    let root = TempDir::new("live-slot");
    let dir = root.join("blobs");
    let a = b"forty bytes of content, stored raw: AAAA".to_vec();
    let b = b"forty bytes of content, stored raw: BBBB".to_vec();
    assert_eq!(a.len(), b.len());
    let (id_a, id_b) = (content_id(&a, false), content_id(&b, false));
    {
        let store = BlobStore::open(&dir).unwrap();
        let mut batch = store.batch().unwrap();
        assert!(batch.add(&id_a, &a).unwrap() && batch.add(&id_b, &b).unwrap());
        batch.commit().unwrap();
        assert!(store.compact(&index_only()).unwrap().index_rebuilt);
    }
    let index = dir.join(file_names(&dir).into_iter().find(|name| name.ends_with(".idx")).unwrap());
    let mut bytes = std::fs::read(&index).unwrap();
    let slots = usize::try_from(INDEX_HEADER_LEN + 8 + FANOUT_LEN).unwrap();
    let slot = usize::try_from(SLOT_LEN).unwrap();
    assert_eq!(bytes.len(), slots + 2 * slot);
    let (first, second) = (slots + 40, slots + slot + 40);
    let offset_of_first: [u8; 8] = bytes[first..first + 8].try_into().unwrap();
    let offset_of_second: [u8; 8] = bytes[second..second + 8].try_into().unwrap();
    assert_ne!(offset_of_first, offset_of_second);
    bytes[first..first + 8].copy_from_slice(&offset_of_second);
    bytes[second..second + 8].copy_from_slice(&offset_of_first);
    // The checksum of everything after the header, then the checksum of
    // header bytes 24 to 55.
    let body = xxh3_64(&bytes[64..]);
    bytes[48..56].copy_from_slice(&body.to_le_bytes());
    let header = xxh3_64(&bytes[24..56]);
    bytes[56..64].copy_from_slice(&header.to_le_bytes());
    std::fs::write(&index, &bytes).unwrap();

    let store = BlobStore::open(&dir).unwrap();
    assert!(store.recovery().is_clean(), "every checksum of the index run is right");
    assert_eq!(store.stats().index_runs, 1);
    let snapshot = store.snapshot();
    let mut out = Vec::new();
    let mut small = [0u8; 8];
    for (id, name) in [(id_a, "a"), (id_b, "b")] {
        let mismatch = |error: &StoreError| {
            matches!(error, StoreError::CorruptFrame { error: FrameError::Mismatch, .. })
        };
        assert!(snapshot.contains(&id));
        assert!(mismatch(&snapshot.get(&id, &mut out).unwrap_err()), "get of {name}");
        assert!(out.is_empty());
        assert!(mismatch(&snapshot.read_range(&id, 0, &mut small).unwrap_err()), "range of {name}");
        assert!(mismatch(&snapshot.frame(&id).unwrap_err()), "frame of {name}");
        assert_eq!(snapshot.info(&id), None, "info of {name}");
    }
}

/// The bytes of the file at `path` with `value` written at `at`.
fn patched(path: &Path, at: usize, value: &[u8]) -> Vec<u8> {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[at..at + value.len()].copy_from_slice(value);
    bytes
}

/// The two sums of a segment trailer repeat what the slots state, and
/// they are handed out as totals. A trailer that states other sums under
/// a right checksum is not a segment: the open says so. Until 2026-11-22
/// nothing checked the sums, and two segments with sums of 2^64 - 1 made
/// `stats` and `compact_tiered` panic on the addition in a debug build
/// (and wrap in a release build).
#[test]
fn a_trailer_whose_sums_differ_from_its_slots_is_damage() {
    let root = TempDir::new("live-sums");
    let dir = root.join("blobs");
    let contents: Vec<Vec<u8>> = (1..=2).map(|seed| synthetic_blob(seed, 700)).collect();
    let mut segments = Vec::new();
    {
        let store = BlobStore::open(&dir).unwrap();
        for content in &contents {
            let mut batch = store.batch().unwrap();
            batch.add(&content_id(content, false), content).unwrap();
            segments.push(batch.commit().unwrap().segment.unwrap());
        }
        let stats = store.stats();
        let real: u64 = contents.iter().map(|content| content.len() as u64).sum();
        assert_eq!((stats.frames, stats.real_bytes), (2, real));
    }
    for segment in &segments {
        let len = usize::try_from(segment.file_bytes).unwrap();
        let trailer = len - 64;
        // Both sums (trailer bytes 16 to 31), then the trailer checksum
        // over trailer bytes 0 to 47.
        let mut bytes = patched(&segment.path, trailer + 16, &[0xff; 16]);
        let sum = xxh3_64(&bytes[trailer..trailer + 48]);
        bytes[trailer + 48..trailer + 56].copy_from_slice(&sum.to_le_bytes());
        std::fs::write(&segment.path, &bytes).unwrap();
    }
    let reader = BlobStore::open_read_only(&dir).unwrap();
    let recovery = reader.recovery();
    assert_eq!(recovery.damaged.len(), 2, "{recovery:?}");
    for (_, reason) in &recovery.damaged {
        assert_eq!(*reason, "trailer sums differ from the slots");
    }
    // No total is taken from such a file, and nothing panics.
    let stats = reader.stats();
    assert_eq!((stats.segments, stats.frames, stats.stored_bytes, stats.real_bytes), (0, 0, 0, 0));
    drop(reader);
    let store = BlobStore::open(&dir).unwrap();
    assert_eq!(store.recovery().damaged.len(), 2);
    assert_eq!(store.compact_tiered(&CompactOptions::default()).unwrap().indexed_blobs, 0);
    assert!(store.snapshot().info(&content_id(&contents[0], false)).is_none());
}

/// An index run whose header states a number of covered segments that
/// does not fit, under right checksums, is damage and not a panic. Until
/// 2026-11-22 rounding that count up to a multiple of 8 overflowed, and a
/// debug build panicked at every open of the store.
#[test]
fn an_index_run_with_an_impossible_segment_count_is_damage() {
    let root = TempDir::new("live-count");
    let dir = root.join("blobs");
    let content = synthetic_blob(3, 400);
    let id = content_id(&content, false);
    {
        let store = BlobStore::open(&dir).unwrap();
        let mut batch = store.batch().unwrap();
        batch.add(&id, &content).unwrap();
        batch.commit().unwrap();
        assert!(store.compact(&index_only()).unwrap().index_rebuilt);
    }
    let index = dir.join(file_names(&dir).into_iter().find(|name| name.ends_with(".idx")).unwrap());
    // The count is at header offset 32; four times it still fits 64
    // bits, the next multiple of 8 does not. Then the header checksum
    // over bytes 24 to 55.
    let count = (1u64 << 62) - 1;
    let mut bytes = patched(&index, 32, &count.to_le_bytes());
    let sum = xxh3_64(&bytes[24..56]);
    bytes[56..64].copy_from_slice(&sum.to_le_bytes());
    std::fs::write(&index, &bytes).unwrap();

    let store = BlobStore::open(&dir).unwrap();
    let recovery = store.recovery();
    assert_eq!(recovery.damaged.len(), 1, "{recovery:?}");
    assert_eq!(recovery.damaged[0].1, "segment list does not fit the file");
    // The index run held nothing the segment lacks.
    let mut out = Vec::new();
    store.snapshot().get(&id, &mut out).unwrap();
    assert_eq!(out, content);
}
