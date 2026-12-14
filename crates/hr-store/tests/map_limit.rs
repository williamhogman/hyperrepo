//! A commit at the mapping limit of the process (Linux).
//!
//! Every open run, segment and index run is one mapping, and Linux gives
//! a process `vm.max_map_count` of them (65,530 by default). A writer
//! that meets the limit cannot map the file it just wrote. This test
//! brings the process to the limit with mappings of its own and commits.
//! The failure is the kernel's own, `ENOMEM` from `mmap`: nothing is
//! injected.
//!
//! What must hold: the commit returns the error, nothing of the batch is
//! left in the directory, the handle is as it was, and once mappings are
//! free again the same batch goes in. Until 2026-11-22 the file was
//! mapped after its rename and the directory sync: the commit returned
//! the error for a batch that was durable under its final name and
//! unknown to the handle, a retry added one more run per try, and two
//! different records for one tree could both be written that way, which
//! README rule 3 excludes.
//!
//! Alone in its binary, and one test: it fills the process's mapping
//! table.

#![cfg(target_os = "linux")]
// mmap(2), munmap(2) and mallopt(3) for the filler; see `fill`.
#![allow(unsafe_code)]
// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::io::Read;

use hr_core::{Mode, TreeEntry};
use hr_store::{BlobStore, StoreError, TreeStore};

use common::{TempDir, Tree, content_id, file_names, git_blob_oid, synthetic_blob, synthetic_tree};

/// A limit above this is not filled: the filler would take hundreds of
/// megabytes of kernel memory. The test then says so and checks nothing.
const LARGEST_LIMIT_FILLED: usize = 2_000_000;

/// Mappings of this process, counted without allocating.
fn mappings() -> usize {
    let mut file = std::fs::File::open("/proc/self/maps").unwrap();
    let mut buffer = [0u8; 65536];
    let mut lines = 0;
    loop {
        let read = file.read(&mut buffer).unwrap();
        if read == 0 {
            return lines;
        }
        lines += buffer[..read].iter().filter(|&&byte| byte == b'\n').count();
    }
}

/// Adds up to `count` mappings of one page each. Neighbours get different
/// protections so that the kernel cannot merge them.
fn fill(count: usize, held: &mut Vec<usize>) {
    for _ in 0..count {
        let prot = if held.len().is_multiple_of(2) { libc::PROT_NONE } else { libc::PROT_READ };
        // SAFETY: an anonymous private mapping with a null hint; the result
        // is checked and only ever passed to munmap.
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                prot,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return;
        }
        held.push(addr as usize);
    }
}

fn release(held: &mut Vec<usize>) {
    for addr in held.drain(..) {
        // SAFETY: each address is a one page mapping made by `fill`.
        unsafe { libc::munmap(addr as *mut libc::c_void, 4096) };
    }
}

/// True for the error of a file that could not be mapped.
fn out_of_mappings<T>(result: &Result<T, StoreError>, op: &str) -> bool {
    matches!(
        result,
        Err(StoreError::Io { op: failed, source, .. })
            if *failed == op && source.raw_os_error() == Some(libc::ENOMEM)
    )
}

#[test]
fn a_commit_that_cannot_map_its_file_leaves_nothing_behind() {
    let limit: usize =
        std::fs::read_to_string("/proc/sys/vm/max_map_count").unwrap().trim().parse().unwrap();
    if limit > LARGEST_LIMIT_FILLED {
        eprintln!("map_limit: NOT RUN, vm.max_map_count is {limit}, above {LARGEST_LIMIT_FILLED}");
        return;
    }
    // Buffers of a megabyte come from the heap, not from a mapping of
    // their own, and the heap is not given back.
    // SAFETY: mallopt only sets tunables of the allocator.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 16 << 20);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 256 << 20);
    }
    let root = TempDir::new("map-limit");
    let tree_dir = root.join("trees");
    let blob_dir = root.join("blobs");
    let blob = git_blob_oid(b"x");
    let one_file =
        |size: u64| Tree::new(vec![TreeEntry::new(b"g", Mode::Regular, blob, size, None).unwrap()]);
    let (with_20, with_21) = (one_file(20), one_file(21));
    assert_eq!(with_20.oid, with_21.oid, "two records for one tree");
    let content = synthetic_blob(5, 2000);
    let id = content_id(&content, false);

    let trees = TreeStore::open(&tree_dir).unwrap();
    let blobs = BlobStore::open(&blob_dir).unwrap();
    // Warm up: everything a commit allocates has been allocated once.
    let mut batch = trees.batch().unwrap();
    batch.add(&synthetic_tree(1, 3).record()).unwrap();
    batch.commit().unwrap();
    let mut batch = blobs.batch().unwrap();
    // Long enough to be compressed, so that the compressor has its memory.
    let warm = synthetic_blob(4, 2000);
    batch.add(&content_id(&warm, false), &warm).unwrap();
    batch.commit().unwrap();
    drop(vec![0u8; 8 << 20]);

    let mut held: Vec<usize> = Vec::with_capacity(limit);
    fill(limit.saturating_sub(mappings() + 12), &mut held);

    // Commit small batches until one fails.
    let mut committed = 1u64;
    let mut failed = None;
    for seed in 2..200u64 {
        let mut batch = trees.batch().unwrap();
        batch.add(&synthetic_tree(seed, 3).record()).unwrap();
        match batch.commit() {
            Ok(_) => committed += 1,
            Err(error) => {
                failed = Some((seed, Err::<(), _>(error)));
                break;
            }
        }
    }
    let (seed, error) = failed.expect("a commit fails at the mapping limit");
    assert!(out_of_mappings(&error, "open run"), "{error:?}");
    let lost = synthetic_tree(seed, 3);
    let before = file_names(&tree_dir);
    assert_eq!(before.len() as u64, committed, "one run per commit that returned Ok: {before:?}");
    assert!(!trees.contains(&lost.oid));

    // The same batch again, as a caller that retries sends it: the same
    // error, and still nothing left behind.
    let mut batch = trees.batch().unwrap();
    assert!(batch.add(&lost.record()).unwrap());
    let retried = batch.commit();
    assert!(out_of_mappings(&retried, "open run"), "{retried:?}");
    // Two records for one tree, neither acknowledged, neither kept.
    for record in [with_20.record(), with_21.record()] {
        let mut batch = trees.batch().unwrap();
        assert!(batch.add(&record).unwrap(), "the store holds no record for the tree");
        let refused = batch.commit();
        assert!(out_of_mappings(&refused, "open run"), "{refused:?}");
    }
    assert_eq!(file_names(&tree_dir), before, "no run and no temporary file");
    assert!(!trees.contains(&with_20.oid));

    // The blob store meets the same limit the same way.
    let blob_files = file_names(&blob_dir);
    let mut batch = blobs.batch().unwrap();
    assert!(batch.add(&id, &content).unwrap());
    let refused = batch.commit();
    assert!(out_of_mappings(&refused, "open segment"), "{refused:?}");
    assert_eq!(file_names(&blob_dir), blob_files, "no segment and no temporary file");
    assert!(!blobs.contains(&id));

    // Mappings are free again. Both handles are sound: the batches that
    // failed go in, and the tree has one record.
    release(&mut held);
    let mut batch = trees.batch().unwrap();
    assert!(batch.add(&lost.record()).unwrap());
    assert!(batch.add(&with_20.record()).unwrap());
    assert_eq!(batch.commit().unwrap().records, 2);
    let mut batch = trees.batch().unwrap();
    assert!(matches!(batch.add(&with_21.record()), Err(StoreError::Conflict { .. })));
    drop(batch);
    let mut batch = blobs.batch().unwrap();
    assert!(batch.add(&id, &content).unwrap());
    assert!(batch.commit().unwrap().segment.is_some());

    // After a restart: one run per acknowledged commit, one record for
    // the tree, nothing to report.
    drop(trees);
    drop(blobs);
    let trees = TreeStore::open(&tree_dir).unwrap();
    assert!(trees.recovery().is_clean(), "{:?}", trees.recovery());
    assert_eq!(file_names(&tree_dir).len() as u64, committed + 1);
    assert_eq!(trees.snapshot().lookup(&with_20.oid, b"g").unwrap().map(|e| e.size()), Some(20));
    assert_eq!(trees.snapshot().verify().unwrap(), trees.stats().records);
    let blobs = BlobStore::open(&blob_dir).unwrap();
    assert!(blobs.recovery().is_clean(), "{:?}", blobs.recovery());
    assert_eq!(blobs.snapshot().verify(1).unwrap(), 2);
}
