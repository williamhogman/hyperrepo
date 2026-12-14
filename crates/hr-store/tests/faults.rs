//! Writes that fail (R-TEST-FAILURE-IS-A-FEATURE): the kernel refuses a
//! write to a file of the store, as it does on a full disk.
//!
//! The fault is real, not simulated: the process's file size limit is set
//! to 600 bytes for the length of one call, so a write that takes a file
//! past that fails with `EFBIG` where a full disk gives `ENOSPC`. A file
//! of the store is longer than that as soon as it has an index.
//!
//! What must hold after a write that failed: the call returned an error,
//! the directory holds the files it held before and no temporary file,
//! the handle reads what it read before, the same batch goes in once the
//! fault is gone, and the next open reports nothing.
//!
//! The limit is the process's, so this file is one test: no other test of
//! the binary writes while the limit is in force. Failures of the rename
//! and of the directory sync are injected in the unit tests of
//! `src/tree/mod.rs` and `src/blob/mod.rs`; a failure to map a file is in
//! `tests/map_limit.rs`.

// The file size limit is set with setrlimit(2); see `with_file_limit`.
#![allow(unsafe_code)]
// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use hr_store::{BlobStore, CompactOptions, StoreError, TreeStore};

use common::{TempDir, content_id, file_names, synthetic_blob, synthetic_tree};

/// Bytes a file may have while the fault is in force.
const LIMIT: u64 = 600;

/// Runs `body` with the largest file this process may write set to
/// [`LIMIT`] bytes, and restores the old limit.
fn with_file_limit<T>(body: impl FnOnce() -> T) -> T {
    let mut old = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: SIG_IGN is a valid disposition for SIGXFSZ, which would
    // otherwise end the process at the first refused write. getrlimit and
    // setrlimit get valid pointers to initialized values.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &raw mut old), 0);
        let new = libc::rlimit { rlim_cur: LIMIT, rlim_max: old.rlim_max };
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &raw const new), 0);
    }
    let value = body();
    // SAFETY: as above; `old` is the value getrlimit returned.
    unsafe {
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &raw const old), 0);
    }
    value
}

/// True for the error of a write the kernel refused for the file's size.
fn too_large<T>(result: &Result<T, StoreError>) -> bool {
    matches!(
        result,
        Err(StoreError::Io { source, .. }) if source.raw_os_error() == Some(libc::EFBIG)
    )
}

/// Content of `len` bytes that zstd cannot shrink.
fn incompressible(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

#[test]
fn a_write_that_fails_leaves_the_store_as_it_was() {
    let root = TempDir::new("faults");

    // The tree store: a batch, then a compaction.
    let dir = root.join("trees");
    let store = TreeStore::open(&dir).unwrap();
    let (one, two) = (synthetic_tree(71, 6), synthetic_tree(72, 6));
    let mut batch = store.batch().unwrap();
    batch.add(&one.record()).unwrap();
    batch.commit().unwrap();
    let before = file_names(&dir);

    let (added, committed) = with_file_limit(|| {
        let mut batch = store.batch().unwrap();
        (batch.add(&two.record()), batch.commit())
    });
    assert!(matches!(added, Ok(true)), "{added:?}");
    assert!(too_large(&committed), "{committed:?}");
    assert!(matches!(committed, Err(StoreError::Io { op: "write run", .. })));
    assert_eq!(file_names(&dir), before, "no run and no temporary file");
    assert!(!store.contains(&two.oid) && store.snapshot().get(&one.oid).is_ok());

    // The fault is gone: the same batch goes in.
    let mut batch = store.batch().unwrap();
    assert!(batch.add(&two.record()).unwrap());
    assert_eq!(batch.commit().unwrap().records, 1);
    let two_runs = file_names(&dir);
    assert_eq!(two_runs.len(), 2);

    let compacted = with_file_limit(|| store.compact_all());
    assert!(too_large(&compacted), "{compacted:?}");
    assert_eq!(file_names(&dir), two_runs, "the inputs stay, the merged run is gone");
    assert_eq!(store.stats().runs, 2);
    assert!(store.snapshot().get(&one.oid).is_ok() && store.snapshot().get(&two.oid).is_ok());
    drop(store);
    let store = TreeStore::open(&dir).unwrap();
    assert!(store.recovery().is_clean(), "{:?}", store.recovery());
    assert_eq!(store.snapshot().verify().unwrap(), 2);
    assert_eq!(store.compact_all().unwrap().merged_runs, 2);
    drop(store);

    // The blob store. Frames go through a buffer of 1 MiB, so where the
    // fault is met depends on the size of what is added.
    let dir = root.join("blobs");
    let store = BlobStore::open(&dir).unwrap();
    let small: Vec<Vec<u8>> = (0..3).map(|i| synthetic_blob(700 + i, 500)).collect();
    let big = incompressible(2 << 20);
    let id = |content: &[u8]| content_id(content, false);

    // (a) Small blobs only: the adds are buffered, the commit meets it.
    let (adds, committed) = with_file_limit(|| {
        let mut batch = store.batch().unwrap();
        let adds: Vec<_> = small.iter().map(|c| batch.add(&id(c), c)).collect();
        (adds, batch.commit())
    });
    assert!(adds.iter().all(|added| matches!(added, Ok(true))), "{adds:?}");
    assert!(too_large(&committed), "{committed:?}");
    assert!(file_names(&dir).is_empty(), "{:?}", file_names(&dir));

    // (b) A small blob, then 2 MiB, then a small one: the second add
    // meets it and ends the batch. The first blob is lost with the file,
    // so nothing more is taken and the commit fails.
    let (first, second, third, len, committed) = with_file_limit(|| {
        let mut batch = store.batch().unwrap();
        let first = batch.add(&id(&small[0]), &small[0]);
        let second = batch.add(&id(&big), &big);
        let third = batch.add(&id(&small[1]), &small[1]);
        (first, second, third, batch.len(), batch.commit())
    });
    assert!(matches!(first, Ok(true)), "{first:?}");
    assert!(too_large(&second), "{second:?}");
    assert!(matches!(third, Err(StoreError::Io { op: "write segment", .. })), "{third:?}");
    assert_eq!(len, 1, "the frame added before the failure");
    assert!(matches!(committed, Err(StoreError::Io { op: "write segment", .. })), "{committed:?}");
    assert!(file_names(&dir).is_empty(), "{:?}", file_names(&dir));

    // (c) Only the 2 MiB blob: the batch's first write fails. The commit
    // fails too. (Until 2026-11-22 it returned `Ok` with no segment: the
    // batch held no frame, so it looked like a batch of nothing new.)
    let (only, committed) = with_file_limit(|| {
        let mut batch = store.batch().unwrap();
        (batch.add(&id(&big), &big), batch.commit())
    });
    assert!(too_large(&only), "{only:?}");
    assert!(matches!(committed, Err(StoreError::Io { op: "write segment", .. })), "{committed:?}");
    assert!(file_names(&dir).is_empty(), "{:?}", file_names(&dir));
    assert_eq!(store.stats().segments, 0);

    // The fault is gone: everything goes in, in two batches.
    let mut out = Vec::new();
    for part in [&small[..], std::slice::from_ref(&big)] {
        let mut batch = store.batch().unwrap();
        for content in part {
            assert!(batch.add(&id(content), content).unwrap());
        }
        assert!(batch.commit().unwrap().segment.is_some());
    }
    let two_segments = file_names(&dir);
    assert_eq!(two_segments.len(), 2);

    // A compaction that merges both segments meets the fault: its files
    // are removed and the segments stay.
    let merge_all = CompactOptions { merge_segments_below: u64::MAX, ..CompactOptions::default() };
    let compacted = with_file_limit(|| store.compact(&merge_all));
    assert!(too_large(&compacted), "{compacted:?}");
    assert_eq!(file_names(&dir), two_segments);
    let stats = store.stats();
    assert_eq!((stats.segments, stats.index_runs, stats.frames), (2, 0, 4));
    for content in small.iter().chain([&big]) {
        store.get(&id(content), &mut out).unwrap();
        assert!(out == *content);
    }
    drop(store);
    let store = BlobStore::open(&dir).unwrap();
    assert!(store.recovery().is_clean(), "{:?}", store.recovery());
    assert_eq!(store.snapshot().verify(2).unwrap(), 4);
    assert_eq!(store.compact(&merge_all).unwrap().merged_segments, 2);
    assert_eq!(store.snapshot().verify(2).unwrap(), 4);
}
