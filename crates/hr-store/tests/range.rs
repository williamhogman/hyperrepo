//! Ranged reads and chunked blobs, through the store's public API.
//!
//! A mount reads a file a READ request at a time, at most 128 KiB (1 MiB
//! with a raised page limit) per request. The store therefore keeps
//! content over 256 KiB in chunks of that size, and `read_range` checks
//! and decodes only the chunks a range touches. These tests hold it to
//! three things: every range of every blob is exactly the content; the
//! work of a read follows the range and not the blob; and damage in one
//! chunk fails the reads that touch it and no others, and is repaired by
//! inserting the blob again.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use hr_core::ContentId;
use hr_store::{BlobStore, CompactOptions, FrameError, StoreError};
use proptest::prelude::*;

use common::{TempDir, assert_blobs_match, config, content_id, file_names, synthetic_blob};

/// The chunk length of FORMAT.md, "Chunked frame".
const CHUNK: usize = 256 << 10;

/// Content of exactly `len` bytes: repetitive text, or noise when
/// `random`, so that chunks are stored compressed or raw.
fn content_of(len: usize, random: bool, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut content = Vec::with_capacity(len + 64);
    content.extend_from_slice(format!("{seed}:").as_bytes());
    while content.len() < len {
        if random {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            content.extend_from_slice(&state.to_le_bytes());
        } else {
            let line = format!("line {} of some repetitive source text\n", content.len());
            content.extend_from_slice(line.as_bytes());
        }
    }
    content.truncate(len);
    content
}

/// Blobs on both sides of the chunking limit, compressible and not, git
/// blobs and LFS objects.
fn fixture() -> Vec<(Vec<u8>, bool)> {
    vec![
        (Vec::new(), false),
        (b"small".to_vec(), false),
        (content_of(3000, false, 1), false),
        (content_of(CHUNK, false, 2), false),
        (content_of(CHUNK + 1, false, 3), false),
        (content_of(2 * CHUNK, true, 4), true),
        (content_of(3 * CHUNK + 12_345, false, 5), true),
        (content_of(2 * CHUNK + 77, true, 6), false),
    ]
}

fn store_with(dir: &TempDir, blobs: &[(Vec<u8>, bool)]) -> BlobStore {
    let store = BlobStore::open(dir.path()).unwrap();
    let mut batch = store.batch().unwrap();
    for (content, lfs) in blobs {
        assert!(batch.add(&content_id(content, *lfs), content).unwrap());
    }
    batch.commit().unwrap();
    store
}

#[test]
fn content_over_the_chunk_length_is_chunked_and_reads_back_by_range() {
    let dir = TempDir::new("range-fixture");
    let blobs = fixture();
    let store = store_with(&dir, &blobs);
    let check = |store: &BlobStore, what: &str| {
        let snapshot = store.snapshot();
        for (content, lfs) in &blobs {
            let info = snapshot.info(&content_id(content, *lfs)).unwrap();
            assert_eq!(info.chunked, content.len() > CHUNK, "{what}: {} bytes", content.len());
            assert!(!(info.chunked && info.compressed), "{what}: one encoding per frame");
        }
        // `assert_blobs_match` reads every blob whole and by range.
        assert_blobs_match(&snapshot, blobs.iter().map(|(content, lfs)| (&content[..], *lfs)));
        assert_eq!(snapshot.verify(2).unwrap(), blobs.len() as u64);
    };
    check(&store, "as inserted");

    // Ranges that sit on the chunk boundaries of the largest blob.
    let (content, lfs) = &blobs[6];
    let id = content_id(content, *lfs);
    let snapshot = store.snapshot();
    let mut out = vec![0u8; 128 << 10];
    for offset in [0, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK - 100, 3 * CHUNK, 3 * CHUNK + 12_000] {
        let read = snapshot.read_range(&id, offset as u64, &mut out).unwrap();
        let expected = &content[offset..(offset + out.len()).min(content.len())];
        assert_eq!(read, expected.len(), "offset {offset}");
        assert!(out[..read] == *expected, "offset {offset}");
    }
    drop(snapshot);

    // Chunked frames survive a compaction, a reopen, and the wire: a
    // second store that receives the frames stores them as they are.
    store.compact(&CompactOptions::default()).unwrap();
    check(&store, "compacted");
    drop(store);
    let store = BlobStore::open(dir.path()).unwrap();
    assert!(store.recovery().is_clean());
    check(&store, "reopened");

    let node_dir = TempDir::new("range-node");
    let node = BlobStore::open(node_dir.path()).unwrap();
    let mut batch = node.batch().unwrap();
    let serving = store.snapshot();
    for (content, lfs) in &blobs {
        let frame = serving.frame(&content_id(content, *lfs)).unwrap();
        assert!(batch.add_frame(frame.as_bytes()).unwrap());
    }
    batch.commit().unwrap();
    check(&node, "received as frames");
}

/// The repair of the review finding "every READ of a large blob decodes
/// the whole blob", as a deterministic check: a read of one request's
/// worth of a 4 MiB blob succeeds although every chunk it does not touch
/// is destroyed. A read that decoded or checked the whole blob could not.
#[test]
fn a_ranged_read_touches_only_the_chunks_of_its_range() {
    let dir = TempDir::new("range-touch");
    let content = content_of(16 * CHUNK, true, 9);
    let id = content_id(&content, false);
    drop(store_with(&dir, &[(content.clone(), false)]));

    // Incompressible content is stored raw: the frame is its 64-byte
    // header, the chunk table (8 bytes and 16 per chunk) and the content.
    let segment = dir.join("0000000001.seg");
    let mut bytes = std::fs::read(&segment).unwrap();
    let chunks_at = 24 + 64 + 8 + 16 * 16;
    assert!(bytes[chunks_at..chunks_at + content.len()] == content[..], "layout as documented");
    // Chunk 5 stays whole; a byte of every other chunk is flipped.
    for chunk in (0..16).filter(|&chunk| chunk != 5) {
        bytes[chunks_at + chunk * CHUNK + 1000] ^= 0x01;
    }
    std::fs::write(&segment, bytes).unwrap();

    let store = BlobStore::open(dir.path()).unwrap();
    assert!(store.recovery().is_clean(), "frame damage is not file damage");
    let snapshot = store.snapshot();
    let mut out = vec![0u8; 128 << 10];
    for offset in [5 * CHUNK, 5 * CHUNK + (128 << 10)] {
        assert_eq!(snapshot.read_range(&id, offset as u64, &mut out).unwrap(), out.len());
        assert!(out[..] == content[offset..offset + out.len()]);
    }
    // One byte into a neighbour, and the read fails closed.
    let corrupt = |result: Result<usize, StoreError>| match result {
        Err(StoreError::CorruptFrame { id: named, error: FrameError::Checksum, .. }) => {
            assert_eq!(named, id.into());
        }
        other => panic!("expected a corrupt frame, got {other:?}"),
    };
    corrupt(snapshot.read_range(&id, (5 * CHUNK - 1) as u64, &mut out));
    corrupt(snapshot.read_range(&id, (6 * CHUNK - 1) as u64, &mut out[..2]));
    corrupt(snapshot.read_range(&id, 0, &mut out));
    let mut whole = Vec::new();
    assert!(matches!(snapshot.get(&id, &mut whole), Err(StoreError::CorruptFrame { .. })));
    assert!(whole.is_empty(), "a failed read leaves no bytes behind");
    assert!(matches!(snapshot.frame(&id), Err(StoreError::CorruptFrame { .. })));
    assert!(snapshot.verify(1).is_err());
    drop(snapshot);

    // Inserting the blob again is the repair: the damaged copy does not
    // count as held, and reads fall through to the new one.
    let mut batch = store.batch().unwrap();
    assert!(batch.add(&id, &content).unwrap(), "a damaged copy is not a duplicate");
    batch.commit().unwrap();
    assert_blobs_match(&store.snapshot(), [(&content[..], false)]);
    // A compaction keeps the intact copy and drops the damaged one.
    let report = store
        .compact(&CompactOptions { merge_segments_below: u64::MAX, ..Default::default() })
        .unwrap();
    assert_eq!((report.merged_segments, report.dropped_damaged), (2, 1), "{report:?}");
    assert_blobs_match(&store.snapshot(), [(&content[..], false)]);
    assert_eq!(store.snapshot().verify(1).unwrap(), 1);
    assert_eq!(file_names(dir.path()).iter().filter(|name| name.ends_with(".seg")).count(), 1);
}

fn any_range_blob() -> impl Strategy<Value = (Vec<u8>, bool)> {
    let len = prop_oneof![
        3 => 0usize..5000,
        2 => CHUNK - 3..CHUNK + 3,
        2 => CHUNK..3 * CHUNK + 100,
    ];
    (len, any::<bool>(), any::<u64>(), any::<bool>())
        .prop_map(|(len, random, seed, lfs)| (content_of(len, random, seed), lfs))
}

proptest! {
    #![proptest_config(config(24))]

    /// Any range of any blob equals the same range of a plain copy of
    /// the content, whatever the store did to its files in between.
    #[test]
    fn ranges_match_a_plain_copy(
        blobs in proptest::collection::vec(any_range_blob(), 1..4),
        ranges in proptest::collection::vec(
            (any::<proptest::sample::Index>(), 0usize..4 * CHUNK, 0usize..2 * CHUNK),
            1..24,
        ),
        compact in any::<bool>(),
    ) {
        let dir = TempDir::new("range-model");
        let store = BlobStore::open(dir.path()).unwrap();
        for (content, lfs) in &blobs {
            let mut batch = store.batch().unwrap();
            batch.add(&content_id(content, *lfs), content).unwrap();
            batch.commit().unwrap();
        }
        if compact {
            store.compact_tiered(&CompactOptions::default()).unwrap();
        }
        let snapshot = store.snapshot();
        let mut out = Vec::new();
        for (which, offset, want) in ranges {
            let (content, lfs) = which.get(&blobs);
            let id: ContentId = content_id(content, *lfs);
            out.clear();
            out.resize(want, 0x5a);
            let read = snapshot.read_range(&id, offset as u64, &mut out).unwrap();
            let expected = content.get(offset..).map_or(&[][..], |rest| &rest[..rest.len().min(want)]);
            prop_assert_eq!(read, expected.len());
            prop_assert!(out[..read] == *expected, "offset {}, want {}", offset, want);
            prop_assert!(out[read..].iter().all(|&byte| byte == 0x5a), "wrote past what it read");
        }
    }
}

/// A use of `synthetic_blob`, so that the shared helper module compiles
/// without a warning in this test binary.
#[test]
fn small_synthetic_blobs_read_by_range() {
    let dir = TempDir::new("range-small");
    let blobs: Vec<(Vec<u8>, bool)> =
        (0..40).map(|seed| (synthetic_blob(seed, 2000), seed % 5 == 0)).collect();
    let store = store_with(&dir, &blobs);
    assert_blobs_match(&store.snapshot(), blobs.iter().map(|(content, lfs)| (&content[..], *lfs)));
}
