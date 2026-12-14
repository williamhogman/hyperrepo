//! Rules of a store directory that the other suites do not reach: a file
//! number is given once, whatever an open removed, and a name that leads
//! to no file is an error, never an empty store.
//!
//! Regression tests of the quorum review of 2026-11-22 (verdict files
//! T25-r2-correctness and T25-r2-evidence under docs/adr/verdicts).

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::os::unix::fs::FileExt;
use std::path::Path;

use hr_store::{BlobStore, CompactOptions, SegmentInfo, StoreError, TreeStore};

use common::{TempDir, assert_blobs_match, content_id, file_names, synthetic_blob};

fn commit(store: &BlobStore, content: &[u8]) -> SegmentInfo {
    let mut batch = store.batch().unwrap();
    assert!(batch.add(&content_id(content, false), content).unwrap());
    batch.commit().unwrap().segment.unwrap()
}

fn index_only() -> CompactOptions {
    CompactOptions { merge_segments_below: 0, ..CompactOptions::default() }
}

/// Flips one bit of the segment's trailer, on disk.
fn damage_trailer(segment: &SegmentInfo) {
    let file = std::fs::OpenOptions::new().read(true).write(true).open(&segment.path).unwrap();
    let at = segment.file_bytes - 20;
    let mut byte = [0u8; 1];
    file.read_exact_at(&mut byte, at).unwrap();
    byte[0] ^= 0x01;
    file.write_all_at(&byte, at).unwrap();
}

/// README rule 7 and FORMAT.md: a file number is never given twice,
/// whatever the extension. A writer open removes index runs it cannot
/// use; the next writer counts from the names it finds. So when the
/// removed run carried the highest number of the directory, the number is
/// kept in the lock file. Until 2026-11-22 it was kept nowhere, and the
/// next start gave it to a new segment.
#[test]
fn a_file_number_is_not_given_again_after_an_open_removed_an_index_run() {
    // Two shapes: the index run covers one segment, or two of which one
    // stays.
    for segments in [1usize, 2] {
        let root = TempDir::new(&format!("directory-number-{segments}"));
        let dir = root.join("blobs");
        let blobs: Vec<Vec<u8>> = (1..=4).map(|seed| synthetic_blob(seed, 500)).collect();
        let store = BlobStore::open(&dir).unwrap();
        let first = commit(&store, &blobs[0]);
        for content in &blobs[1..segments] {
            commit(&store, content);
        }
        assert!(store.compact(&index_only()).unwrap().index_rebuilt);
        drop(store);
        let index = format!("{:010}.idx", segments + 1);
        assert_eq!(file_names(&dir).last(), Some(&index), "the index run has the highest number");
        assert_eq!(std::fs::read(dir.join("LOCK")).unwrap(), b"", "nothing to remember yet");

        // Segment 1 fails its check at the next open and is set aside.
        // The index run names it, so the run is of no use and is removed.
        damage_trailer(&first);
        let store = BlobStore::open(&dir).unwrap();
        let recovery = store.recovery();
        assert_eq!(recovery.damaged.len(), 1, "{recovery:?}");
        assert_eq!(recovery.obsolete, [dir.join(&index)], "{recovery:?}");
        assert_eq!(store.stats().index_runs, 0);
        assert_blobs_match(&store.snapshot(), blobs[1..segments].iter().map(|c| (&c[..], false)));
        drop(store);
        let names = file_names(&dir);
        assert!(!names.contains(&index), "{names:?}");
        assert!(names.contains(&"0000000001.seg.damaged".to_owned()), "{names:?}");
        // No name carries the run's number any more. The lock file does.
        let taken = format!("{:010}\n", segments + 1);
        assert_eq!(std::fs::read(dir.join("LOCK")).unwrap(), taken.as_bytes());

        // The next start of the writer publishes under a new number.
        let store = BlobStore::open(&dir).unwrap();
        assert!(store.recovery().is_clean(), "{:?}", store.recovery());
        let next = commit(&store, &blobs[3]);
        assert_eq!(next.number as usize, segments + 2, "{:?}", file_names(&dir));
        drop(store);

        // And so does every later one: the names carry the numbers again.
        let store = BlobStore::open(&dir).unwrap();
        assert!(store.compact(&index_only()).unwrap().index_rebuilt);
        let names = file_names(&dir);
        assert_eq!(names.last(), Some(&format!("{:010}.idx", segments + 3)), "{names:?}");
        let mut kept: Vec<&Vec<u8>> = blobs[1..segments].iter().collect();
        kept.push(&blobs[3]);
        assert_blobs_match(&store.snapshot(), kept.iter().map(|c| (&c[..], false)));
        assert_eq!(store.snapshot().verify(1).unwrap(), kept.len() as u64);
    }
}

/// A listed name that cannot be opened. A name that leads nowhere stands
/// for a file a compaction removes between a reader's listing and its
/// open, every time the reader tries. The reader lists again a bounded
/// number of times and then says `Busy`; it never returns a store that
/// lacks the file. A writer has no one to wait for: it reports the error.
#[test]
fn a_file_that_vanishes_under_every_listing_is_busy_for_a_reader() {
    fn nowhere(dir: &Path, name: &str) {
        std::os::unix::fs::symlink(dir.join("no-such-file"), dir.join(name)).unwrap();
    }
    let not_found = |error: &StoreError| {
        matches!(error, StoreError::Io { source, .. }
            if source.kind() == std::io::ErrorKind::NotFound)
    };
    let root = TempDir::new("directory-busy");

    let trees = root.join("trees");
    drop(TreeStore::open(&trees).unwrap());
    nowhere(&trees, "0000000007.run");
    let reader = TreeStore::open_read_only(&trees).unwrap_err();
    assert!(matches!(&reader, StoreError::Busy { path } if *path == trees), "{reader:?}");
    let writer = TreeStore::open(&trees).unwrap_err();
    assert!(not_found(&writer), "{writer:?}");

    for name in ["0000000007.seg", "0000000007.idx"] {
        let blobs = root.join(name);
        drop(BlobStore::open(&blobs).unwrap());
        nowhere(&blobs, name);
        let reader = BlobStore::open_read_only(&blobs).unwrap_err();
        assert!(
            matches!(&reader, StoreError::Busy { path } if *path == blobs),
            "{name}: {reader:?}"
        );
        let writer = BlobStore::open(&blobs).unwrap_err();
        assert!(not_found(&writer), "{name}: {writer:?}");
    }

    // A reader that is already open and refreshes gets the same answer
    // and keeps what it had.
    let dir = root.join("refresh");
    let writer = BlobStore::open(&dir).unwrap();
    let content = synthetic_blob(9, 300);
    commit(&writer, &content);
    let reader = BlobStore::open_read_only(&dir).unwrap();
    nowhere(&dir, "0000000009.seg");
    assert!(matches!(reader.refresh(), Err(StoreError::Busy { .. })));
    assert_blobs_match(&reader.snapshot(), [(&content[..], false)]);
}
