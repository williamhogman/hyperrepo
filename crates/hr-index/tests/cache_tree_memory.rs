//! The memory `Index::check_cache_tree` needs.
//!
//! The check is offered to a doctor command, which runs it on whatever
//! index a worktree holds. An index is small where its directory tree is
//! deep, because version 4 stores every path as a difference: a chain of
//! 16,000 directories with one file is a file of 450 kB. A check that
//! keys a map by every directory's full path needs the square of the
//! depth for it. This test holds the check to memory in proportion to the
//! number of directories, counted by an allocator of its own.

// Test helpers outside `#[test]` functions may unwrap too: any failure here
// is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// A counting allocator cannot be written without unsafe. The blocks below
// only forward to the system allocator.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use hr_core::{Mode, Oid};
use hr_index::{Index, IndexWriter, Tail, Trailer, WriteVersion, ZERO_STAT};

/// Bytes allocated and not yet freed, and the highest value that had.
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;

fn grew(by: usize) {
    let live = LIVE.fetch_add(by, Ordering::Relaxed) + by;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every call is forwarded unchanged to the system allocator; the
// counters are atomics, so touching them inside the allocator cannot
// allocate or recurse.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grew(layout.size());
        // SAFETY: the caller's contract is passed on as it is.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller's contract is passed on as it is.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size >= layout.size() {
            grew(new_size - layout.size());
        } else {
            LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        // SAFETY: the caller's contract is passed on as it is.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// How far the live bytes rose above their starting value while `body`
/// ran. This file holds one test, so no other thread of the test binary
/// allocates at the same time.
fn peak_of(body: impl FnOnce()) -> usize {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    body();
    PEAK.load(Ordering::Relaxed).saturating_sub(before)
}

/// The index of one file below a chain of `depth` directories.
fn deep_index(depth: usize) -> Vec<u8> {
    let tree = Oid::from_bytes([0x77; 20]);
    let mut writer = IndexWriter::new();
    let mut session = writer.begin(WriteVersion::V4, &tree);
    for _ in 0..depth {
        session.enter_tree(b"a", &tree).unwrap();
    }
    session.entry(b"f", Mode::Regular, &Oid::from_bytes([0xbb; 20]), &ZERO_STAT).unwrap();
    for _ in 0..depth {
        session.leave_tree().unwrap();
    }
    session.finish(&Tail::plain(Trailer::Zero)).unwrap().to_vec()
}

#[test]
fn check_cache_tree_needs_memory_in_proportion_to_the_directories() {
    let mut peaks = Vec::new();
    for depth in [2_000usize, 8_000] {
        let bytes = deep_index(depth);
        let index = Index::parse(&bytes).unwrap();
        let mut outcome = None;
        let peak = peak_of(|| outcome = Some(index.check_cache_tree()));
        assert_eq!(outcome, Some(Ok(())));
        println!(
            "RESULT cache_tree.check.peak_bytes {peak} bytes depth={depth} file_bytes={} per_directory={}",
            bytes.len(),
            peak / depth
        );
        assert!(
            peak <= 1024 * depth,
            "depth {depth}: {peak} bytes, more than 1 KiB for each directory"
        );
        peaks.push(peak);
    }
    // Four times the directories: about four times the memory, not sixteen.
    assert!(
        peaks[1] <= 6 * peaks[0],
        "four times the directories needed {} bytes after {}",
        peaks[1],
        peaks[0]
    );
}
