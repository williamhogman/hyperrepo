//! What the checks on every read cost: the two tables of the README,
//! "What the repair of 2026-11-22 costs".
//!
//! ```sh
//! cargo test -p hr-store --release --test review_cost -- --ignored --nocapture --test-threads=1
//! ```
//!
//! prints `RESULT <metric> <value> <unit> <conditions>` lines. The two
//! tests are the timing tests of the necessity reviewer of round 2
//! (verdict file T25-r2-necessity under docs/adr/verdicts), kept here so
//! that the numbers can be taken again (T25-r3-evidence asked for that).
//! The first also times the full check of a record, which is what the
//! bit per record of a run saves on every read after the first
//! (T25-r3-necessity asked for that number).
//!
//! The blob test writes blobs of up to `HR_STORE_COST_MAX_MIB` MiB
//! (2,048 by default) into the temporary directory and holds one of them
//! in memory. Times are means over the stated number of operations, the
//! best and the median of the stated rounds: no percentiles of single
//! operations, so these are not latency results
//! (R-PERF-PERCENTILES-AND-COLD-WARM). All warm.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::hint::black_box;
use std::time::Instant;

use hr_core::{Mode, Oid, TreeEntryRef};
use hr_store::{BlobStore, RecordBuilder, TreeStore, TreeView};
use xxhash_rust::xxh3::xxh3_64;

use common::{TempDir, content_id};

/// Content longer than this is stored in chunks of this size.
const CHUNK: usize = 256 << 10;

fn result(metric: &str, value: u128, unit: &str, what: &str) {
    println!("RESULT {metric} {value} {unit} {what}");
}

/// Runs `body` `rounds` times and returns the best and the median of
/// what it returns: nanoseconds per operation.
fn best_and_median(rounds: usize, mut body: impl FnMut() -> u128) -> (u128, u128) {
    let mut times: Vec<u128> = (0..rounds).map(|_| body()).collect();
    times.sort_unstable();
    (times[0], times[times.len() / 2])
}

/// Nanoseconds per call of `body`, over `calls` calls.
fn per_call(calls: usize, mut body: impl FnMut()) -> u128 {
    let started = Instant::now();
    for _ in 0..calls {
        body();
    }
    started.elapsed().as_nanos() / calls as u128
}

fn incompressible(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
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

/// Adds a tree of regular files with these names (given in git tree
/// order) and returns its oid.
fn add_tree(store: &TreeStore, names: &[Vec<u8>]) -> Oid {
    let blob = Oid::from_bytes([5; 20]);
    let entries: Vec<TreeEntryRef<'_>> = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            TreeEntryRef::new(name, Mode::Regular, blob, 1000 + i as u64, None).unwrap()
        })
        .collect();
    let mut builder = RecordBuilder::new();
    for entry in &entries {
        builder.push(entry).unwrap();
    }
    let tree =
        TreeView::parse(builder.finish(&Oid::ZERO).unwrap()).unwrap().git_tree_oid().unwrap();
    let mut batch = store.batch().unwrap();
    assert!(batch.add_entries(&tree, entries).unwrap());
    batch.commit().unwrap();
    tree
}

/// A tree lookup checks the checksum of the record it reads, every time,
/// so its time follows the width of the directory. Beside it: the
/// checksum of the record alone, and the full check of the record
/// (`TreeView::parse`), which a lookup makes on the first read of a
/// record in a process and which the bit per record saves after that.
#[test]
#[ignore = "review benchmark: run explicitly with --ignored --nocapture"]
fn review_cost_of_a_tree_lookup_by_directory_width() {
    let dir = TempDir::new("cost-lookup");
    let store = TreeStore::open(&dir.join("trees")).unwrap();
    for count in [8usize, 32, 256, 2048] {
        let names: Vec<Vec<u8>> =
            (0..count).map(|i| format!("module-{i:05}.ts").into_bytes()).collect();
        let tree = add_tree(&store, &names);
        let snapshot = store.snapshot();
        let record = snapshot.get(&tree).unwrap().as_bytes();
        let lookups = 300_000usize;
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut pick = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % count as u64).unwrap()
        };
        let lookup = best_and_median(7, || {
            per_call(lookups, || {
                let name = &names[pick()];
                black_box(snapshot.lookup(black_box(&tree), name).unwrap().unwrap().size());
            })
        });
        let checksum = best_and_median(7, || {
            per_call(lookups / 50, || {
                black_box(xxh3_64(black_box(&record[8..])));
            })
        });
        let full_check = best_and_median(7, || {
            per_call(lookups / 50, || {
                black_box(TreeView::parse(black_box(record)).unwrap().len());
            })
        });
        let what = format!("directory of {count} entries, record of {} bytes", record.len());
        for (metric, (best, median), rounds) in [
            ("tree_lookup", lookup, lookups),
            ("record_checksum_alone", checksum, lookups / 50),
            ("record_full_check_alone", full_check, lookups / 50),
        ] {
            result(
                metric,
                best,
                "ns",
                &format!("{what}; best of 7 rounds of {rounds}, median {median} ns"),
            );
        }
    }
}

/// What one small read of a chunked blob costs as the blob grows. The
/// content does not compress, so every chunk is stored raw and a 4 KiB
/// read touches one chunk: one checksum over 256 KiB, one copy, and the
/// check of the blob's chunk table, 16 bytes per chunk.
#[test]
#[ignore = "review benchmark: run explicitly with --ignored --nocapture"]
fn review_cost_of_a_small_read_as_the_blob_grows() {
    let largest = std::env::var("HR_STORE_COST_MAX_MIB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(2048usize);
    let dir = TempDir::new("cost-read");
    let store = BlobStore::open(&dir.join("blobs")).unwrap();
    for mib in [16usize, 256, 2048] {
        if mib > largest {
            println!("NOT RUN: a blob of {mib} MiB (HR_STORE_COST_MAX_MIB is {largest})");
            continue;
        }
        let content = incompressible(mib << 20, mib as u64 + 77);
        let id = content_id(&content, false);
        let mut batch = store.batch().unwrap();
        batch.add(&id, &content).unwrap();
        batch.commit().unwrap();
        let snapshot = store.snapshot();
        assert!(snapshot.info(&id).unwrap().chunked);
        let mut out = vec![0u8; 4096];
        // Offset 0, and the last chunk-aligned offset that leaves 4 KiB.
        let last = (content.len() - 4096) / CHUNK * CHUNK;
        let reads = 400usize;
        let one_chunk = best_and_median(5, || {
            per_call(reads, || {
                black_box(xxh3_64(black_box(&content[..CHUNK])));
            })
        });
        for (place, offset) in [("the first chunk", 0), ("the last chunk", last)] {
            let (best, median) = best_and_median(5, || {
                per_call(reads, || {
                    let read = snapshot.read_range(black_box(&id), offset as u64, &mut out);
                    assert_eq!(read.unwrap(), 4096);
                })
            });
            assert_eq!(out, content[offset..offset + 4096]);
            result(
                "read_range_4k",
                best,
                "ns",
                &format!(
                    "blob of {mib} MiB in {} chunks, in {place}; best of 5 rounds of {reads}, \
                     median {median} ns; xxh3-64 of one 256 KiB chunk alone {} ns",
                    content.len().div_ceil(CHUNK),
                    one_chunk.0
                ),
            );
        }
    }
}
