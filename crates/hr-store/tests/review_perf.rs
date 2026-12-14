//! Review evidence, performance and API lens (2026-11-19).
//!
//! These are measurements and demonstrations written by an independent
//! reviewer, not part of the crate's own suite. Every test is ignored so
//! that the default gate stays as the builders left it. Run them with:
//!
//! ```sh
//! cargo test -p hr-store --release --test review_perf -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Lines starting with `RESULT` are measurements (indications on a loaded
//! machine; ratios matter more than absolutes). Lines starting with
//! `FINDING` state a property that the code does not have today.

// Benchmark helpers outside `#[test]` functions may unwrap too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// A counting allocator cannot be written without unsafe. The two blocks
// below only forward to the system allocator.
#![allow(unsafe_code)]
#![allow(clippy::cast_precision_loss)]

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::time::Instant;

use hr_core::{ContentId, Oid};
use hr_store::{BlobStore, CompactOptions, TreeStore};

use common::{TempDir, Tree, content_id, synthetic_blob, synthetic_tree};

thread_local! {
    /// Allocations made by this thread since it started.
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
    static ALLOCATED_BYTES: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: every call is forwarded unchanged to the system allocator, which
// upholds the contract; the counters are plain thread-local cells without
// destructors, so touching them inside the allocator cannot recurse.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        let _ = ALLOCATED_BYTES.try_with(|n| n.set(n.get() + layout.size() as u64));
        // SAFETY: the caller's contract is passed on as it is.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract is passed on as it is.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        let _ = ALLOCATED_BYTES.try_with(|n| n.set(n.get() + new_size as u64));
        // SAFETY: the caller's contract is passed on as it is.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Allocations (count, bytes) this thread makes while `body` runs.
fn allocations<T>(body: impl FnOnce() -> T) -> (u64, u64, T) {
    let (count, bytes) = (ALLOCATIONS.get(), ALLOCATED_BYTES.get());
    let value = body();
    (ALLOCATIONS.get() - count, ALLOCATED_BYTES.get() - bytes, value)
}

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 >> 16).unwrap()
    }
}

fn load_average() -> String {
    std::process::Command::new("sysctl")
        .args(["-n", "vm.loadavg"])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| text.split_whitespace().nth(1).map(str::to_owned))
        .or_else(|| {
            std::fs::read_to_string("/proc/loadavg")
                .ok()
                .and_then(|text| text.split(' ').next().map(str::to_owned))
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

fn result(metric: &str, value: f64, unit: &str, what: &str) {
    let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
    println!(
        "RESULT review.{metric} {value:.2} {unit} {what}; {} {}, {profile}, 1 thread, load {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        load_average()
    );
}

/// The shortest of `rounds` runs of `body`, in seconds.
fn best(rounds: usize, mut body: impl FnMut()) -> f64 {
    (0..rounds)
        .map(|_| {
            let start = Instant::now();
            body();
            start.elapsed().as_secs_f64()
        })
        .fold(f64::INFINITY, f64::min)
}

const TREES: usize = 20_000;
const ENTRIES_PER_TREE: usize = 50;
const LOOKUPS: usize = 400_000;

/// An oid no synthetic tree has.
fn absent_oid(i: usize) -> Oid {
    let mut bytes = [0xa5u8; 20];
    bytes[..8].copy_from_slice(&(i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes());
    Oid::from_bytes(bytes)
}

/// Lookup cost against the number of runs a lookup has to search, open
/// time against the number of runs, iteration and insert throughput.
/// The repair of "tree runs are searched newest first": a store shaped as
/// tiered compaction leaves it, one large old run and small young ones.
/// A lookup searches the largest run first, so the old trees, which are
/// nearly all the trees of any commit, cost what they cost with one run.
/// The young trees pay for the large run's index first.
#[test]
#[ignore = "review benchmark: run explicitly with --ignored --nocapture"]
fn tree_lookup_in_a_store_of_one_large_and_nine_small_runs() {
    let trees: Vec<Tree> = (0..TREES).map(|i| synthetic_tree(i as u64, ENTRIES_PER_TREE)).collect();
    let records: Vec<Vec<u8>> = trees.iter().map(Tree::record).collect();
    let small = 100;
    let large = TREES - 9 * small;
    let shape = format!(
        "{TREES} trees x {ENTRIES_PER_TREE} entries; one run of {large} trees, then 9 runs of {small}"
    );
    let dir = TempDir::new("review-tree-tiered-shape");
    let store = TreeStore::open(dir.path()).unwrap();
    let mut at = 0;
    for len in std::iter::once(large).chain(std::iter::repeat_n(small, 9)) {
        let mut writer = store.batch().unwrap();
        for record in &records[at..at + len] {
            writer.add(record).unwrap();
        }
        writer.commit().unwrap();
        at += len;
    }
    assert_eq!(store.stats().runs, 10);

    let mut rng = XorShift(0x1234_5678_9abc_def1);
    // 256 trees of the large run, and 256 of the small young runs.
    let old: Vec<(usize, usize)> =
        (0..LOOKUPS).map(|_| (rng.next() % 256, rng.next() % ENTRIES_PER_TREE)).collect();
    let young: Vec<(usize, usize)> =
        old.iter().map(|&(t, e)| (large + (t * 7) % (9 * small), e)).collect();
    let pass = |queries: &[(usize, usize)]| {
        let snapshot = store.snapshot();
        let mut found = 0u64;
        for &(tree, entry) in queries {
            let tree = &trees[tree];
            let name = tree.entries[entry % tree.entries.len()].as_ref().name();
            found += snapshot.lookup(&tree.oid, name).unwrap().unwrap().size() & 1;
        }
        black_box(found);
    };
    for (label, queries) in [("old_trees", &old), ("young_trees", &young)] {
        pass(queries);
        let secs = best(5, || pass(queries));
        result(
            &format!("tree.lookup.hit.{label}.1_large_9_small_runs"),
            secs * 1e9 / queries.len() as f64,
            "ns/op",
            &format!("{shape}; (tree, name) hit in 256 cache-resident trees, min of 5"),
        );
    }
}

#[test]
#[ignore = "review benchmark: run explicitly with --ignored --nocapture"]
fn review_tree_lookup_and_open_by_run_count() {
    let trees: Vec<Tree> = (0..TREES).map(|i| synthetic_tree(i as u64, ENTRIES_PER_TREE)).collect();
    let records: Vec<Vec<u8>> = trees.iter().map(Tree::record).collect();
    let record_bytes: usize = records.iter().map(Vec::len).sum();
    let shape = format!("{TREES} trees x {ENTRIES_PER_TREE} entries, {record_bytes} record bytes");

    let mut rng = XorShift(0x1234_5678_9abc_def1);
    let wide: Vec<(usize, usize)> =
        (0..LOOKUPS).map(|_| (rng.next() % TREES, rng.next() % ENTRIES_PER_TREE)).collect();
    let hot: Vec<(usize, usize)> = wide.iter().map(|&(t, e)| (t % 256, e)).collect();
    // The trees a store with many runs searches longest for: the oldest.
    let oldest: Vec<(usize, usize)> = wide.iter().map(|&(t, e)| (t % 128, e)).collect();
    let absent: Vec<Oid> = (0..4096).map(absent_oid).collect();

    for runs in [1usize, 10, 100] {
        let dir = TempDir::new("review-tree");
        let store = TreeStore::open(dir.path()).unwrap();
        let start = Instant::now();
        for batch in records.chunks(TREES.div_ceil(runs)) {
            let mut writer = store.batch().unwrap();
            for record in batch {
                writer.add(record).unwrap();
            }
            writer.commit().unwrap();
        }
        let took = start.elapsed().as_secs_f64();
        assert_eq!(store.stats().runs, runs);
        result(
            &format!("tree.insert.{runs}_batches"),
            (TREES * ENTRIES_PER_TREE) as f64 / took,
            "entries/s",
            &format!("{shape}; full check + SHA-1 + write + 2 syncs per batch, no compaction"),
        );

        let pass = |queries: &[(usize, usize)]| {
            let snapshot = store.snapshot();
            let mut found = 0u64;
            for &(tree, entry) in queries {
                let tree = &trees[tree];
                let name = tree.entries[entry % tree.entries.len()].as_ref().name();
                found += snapshot.lookup(&tree.oid, name).unwrap().unwrap().size() & 1;
            }
            black_box(found);
        };
        // First pass: pays the full check of every record once.
        pass(&wide);
        for (label, queries) in [("hot256", &hot), ("wide", &wide), ("oldest128", &oldest)] {
            let secs = best(5, || pass(queries));
            result(
                &format!("tree.lookup.hit.{label}.{runs}_runs"),
                secs * 1e9 / queries.len() as f64,
                "ns/op",
                &format!("{shape}; (tree, name) hit, snapshot reused, min of 5"),
            );
        }
        // A name that is not in the directory: what `rg` probes for
        // (.gitignore, .ignore, .rgignore) in every directory.
        let secs = best(5, || {
            let snapshot = store.snapshot();
            let mut found = 0u64;
            for &(tree, _) in &hot {
                found +=
                    u64::from(snapshot.lookup(&trees[tree].oid, b".gitignore").unwrap().is_some());
            }
            black_box(found);
        });
        result(
            &format!("tree.lookup.name_miss.hot256.{runs}_runs"),
            secs * 1e9 / hot.len() as f64,
            "ns/op",
            &format!("{shape}; tree present, name absent, min of 5"),
        );
        // A tree no run holds: every run is searched.
        let secs = best(5, || {
            let snapshot = store.snapshot();
            let mut found = 0u64;
            for _ in 0..(LOOKUPS / absent.len()) {
                for oid in &absent {
                    found += u64::from(snapshot.contains(oid));
                }
            }
            black_box(found);
        });
        result(
            &format!("tree.contains.miss.{runs}_runs"),
            secs * 1e9 / (LOOKUPS / absent.len() * absent.len()) as f64,
            "ns/op",
            &format!("{shape}; tree absent from every run, min of 5"),
        );
        // A snapshot per request, as the README tells a mount to take.
        let secs = best(5, || {
            let mut found = 0u64;
            for &(tree, entry) in &hot {
                let tree = &trees[tree];
                let name = tree.entries[entry % tree.entries.len()].as_ref().name();
                let snapshot = store.snapshot();
                found += snapshot.lookup(&tree.oid, name).unwrap().unwrap().size() & 1;
            }
            black_box(found);
        });
        result(
            &format!("tree.lookup.hit.hot256.snapshot_per_lookup.{runs}_runs"),
            secs * 1e9 / hot.len() as f64,
            "ns/op",
            &format!("{shape}; one store.snapshot() per lookup, min of 5"),
        );
        if runs == 1 {
            let secs = best(5, || {
                let snapshot = store.snapshot();
                let mut sum = 0u64;
                for tree in &trees {
                    for entry in snapshot.get(&tree.oid).unwrap().iter() {
                        sum = sum.wrapping_add(entry.unwrap().size());
                    }
                }
                black_box(sum);
            });
            result(
                "tree.iterate",
                secs * 1e9 / (TREES * ENTRIES_PER_TREE) as f64,
                "ns/entry",
                &format!("{shape}; every entry of every tree, min of 5"),
            );
        }
        drop(store);
        let secs = best(5, || {
            let store = TreeStore::open(dir.path()).unwrap();
            black_box(store.stats());
        });
        result(
            &format!("tree.open.{runs}_runs"),
            secs * 1e6,
            "us",
            &format!("{shape}; writer open, page cache warm, min of 5"),
        );
    }
}

/// What `compact_tiered` after every batch (as hr-ingest calls it) does
/// over many small commits: number of runs, bytes rewritten, time.
#[test]
#[ignore = "review benchmark: run explicitly with --ignored --nocapture"]
fn review_tree_tiered_compaction_over_many_commits() {
    const COMMITS: usize = 1_000;
    const TREES_PER_COMMIT: usize = 15;
    const WIDTH: usize = 20;
    let dir = TempDir::new("review-tiered");
    let store = TreeStore::open(dir.path()).unwrap();
    let mut inserted_bytes = 0u64;
    let mut rewritten_bytes = 0u64;
    let mut compactions = 0u64;
    let mut max_runs = 0usize;
    let mut sum_runs = 0usize;
    let mut insert_secs = 0f64;
    let mut compact_secs: Vec<f64> = Vec::new();
    for commit in 0..COMMITS {
        let records: Vec<Vec<u8>> = (0..TREES_PER_COMMIT)
            .map(|i| {
                synthetic_tree((commit * TREES_PER_COMMIT + i) as u64 + 1_000_000, WIDTH).record()
            })
            .collect();
        let start = Instant::now();
        let mut batch = store.batch().unwrap();
        for record in &records {
            batch.add(record).unwrap();
            inserted_bytes += record.len() as u64;
        }
        batch.commit().unwrap();
        insert_secs += start.elapsed().as_secs_f64();
        let start = Instant::now();
        let done = store.compact_tiered().unwrap();
        compact_secs.push(start.elapsed().as_secs_f64());
        if done.merged_runs > 0 {
            compactions += 1;
            rewritten_bytes += done.bytes_after;
        }
        let runs = store.stats().runs;
        max_runs = max_runs.max(runs);
        sum_runs += runs;
    }
    let shape = format!("{COMMITS} commits x {TREES_PER_COMMIT} trees x {WIDTH} entries");
    result("tree.tiered.runs.max", max_runs as f64, "runs", &shape);
    result("tree.tiered.runs.mean", sum_runs as f64 / COMMITS as f64, "runs", &shape);
    result("tree.tiered.runs.final", store.stats().runs as f64, "runs", &shape);
    result("tree.tiered.compactions", compactions as f64, "compactions", &shape);
    result(
        "tree.tiered.write_amplification",
        rewritten_bytes as f64 / inserted_bytes as f64,
        "x",
        &format!("{shape}; run bytes written by compactions / record bytes inserted"),
    );
    result(
        "tree.tiered.files_per_commit",
        (COMMITS as u64 + compactions) as f64 / COMMITS as f64,
        "files",
        &format!("{shape}; run files created and synced per commit (each is 2 syncs)"),
    );
    compact_secs.sort_by(f64::total_cmp);
    result("tree.tiered.insert.mean", insert_secs * 1e3 / COMMITS as f64, "ms/commit", &shape);
    result(
        "tree.tiered.compact.mean",
        compact_secs.iter().sum::<f64>() * 1e3 / COMMITS as f64,
        "ms/commit",
        &shape,
    );
    result("tree.tiered.compact.p99", compact_secs[COMMITS * 99 / 100] * 1e3, "ms", &shape);
}

/// Allocations on the read paths a mount uses, counted exactly.
#[test]
#[ignore = "review demonstration: run explicitly with --ignored --nocapture"]
fn review_allocations_on_read_paths() {
    let dir = TempDir::new("review-alloc");
    let tree_store = TreeStore::open(&dir.join("trees")).unwrap();
    let tree = synthetic_tree(7, 50);
    let mut batch = tree_store.batch().unwrap();
    batch.add(&tree.record()).unwrap();
    batch.commit().unwrap();
    let name = tree.entries[10].as_ref().name().to_vec();

    let blob_store = BlobStore::open(&dir.join("blobs")).unwrap();
    let small_raw = b"tiny".to_vec();
    let small_zstd: Vec<u8> = b"fn main() { println!(\"hello\"); }\n".repeat(100);
    let large: Vec<u8> = b"fn main() { println!(\"hello hyperrepo\"); }\n".repeat(24_000);
    let ids: Vec<ContentId> =
        [&small_raw, &small_zstd, &large].iter().map(|c| content_id(c, false)).collect();
    let mut batch = blob_store.batch().unwrap();
    for (id, content) in ids.iter().zip([&small_raw, &small_zstd, &large]) {
        batch.add(id, content).unwrap();
    }
    batch.commit().unwrap();

    let mut out = Vec::with_capacity(large.len());
    // Warm up: the first read of a record checks it, and the first decode
    // on a thread makes the thread's zstd context.
    let (first_decode_allocs, first_decode_bytes, ()) =
        allocations(|| blob_store.get(&ids[1], &mut out).unwrap());
    tree_store.snapshot().lookup(&tree.oid, &name).unwrap().unwrap();

    let report = |what: &str, (count, bytes, ()): (u64, u64, ())| {
        println!("RESULT review.alloc.{what} {count} allocations {bytes} bytes");
        count
    };
    println!(
        "RESULT review.alloc.blob_get.first_on_thread {first_decode_allocs} allocations {first_decode_bytes} bytes"
    );
    let mut total = 0;
    total += report("tree_snapshot", allocations(|| drop(black_box(tree_store.snapshot()))));
    total += report(
        "tree_lookup_hit",
        allocations(|| {
            black_box(tree_store.snapshot().lookup(&tree.oid, &name).unwrap().unwrap().size());
        }),
    );
    total += report(
        "tree_lookup_name_miss",
        allocations(|| {
            black_box(tree_store.snapshot().lookup(&tree.oid, b".gitignore").unwrap().is_none());
        }),
    );
    total += report(
        "tree_lookup_tree_missing",
        allocations(|| {
            black_box(tree_store.snapshot().lookup(&absent_oid(1), b"x").is_err());
        }),
    );
    total += report(
        "tree_iterate_50",
        allocations(|| {
            let snapshot = tree_store.snapshot();
            let mut sum = 0u64;
            for entry in snapshot.get(&tree.oid).unwrap().iter() {
                sum += entry.unwrap().size();
            }
            black_box(sum);
        }),
    );
    for (label, id) in [("raw_4B", &ids[0]), ("zstd_3kB", &ids[1]), ("zstd_1MB", &ids[2])] {
        total += report(
            &format!("blob_get.{label}"),
            allocations(|| blob_store.get(id, &mut out).unwrap()),
        );
    }
    total += report(
        "blob_contains",
        allocations(|| {
            black_box(blob_store.contains(&ids[2]));
        }),
    );
    total += report(
        "blob_frame",
        allocations(|| {
            black_box(blob_store.snapshot().frame(&ids[2]).unwrap().as_bytes().len());
        }),
    );
    total += report(
        "blob_export_3",
        allocations(|| {
            // One snapshot, one frame per id: what a server's batch read
            // is. (`BlobStore::export` was this loop and had no caller.)
            let serving = blob_store.snapshot();
            for id in &ids {
                black_box(serving.frame(id).map(|f| f.as_bytes().len()).unwrap_or(0));
            }
        }),
    );
    // A cold buffer: how many times is the content copied or the buffer
    // grown when the caller has no capacity yet?
    report(
        "blob_get.zstd_1MB.empty_buffer",
        allocations(|| {
            let mut fresh = Vec::new();
            blob_store.get(&ids[2], &mut fresh).unwrap();
            black_box(fresh.len());
        }),
    );
    assert_eq!(total, 0, "a warm read path allocated");
}

/// Blob read cost by size, split into its parts, and what a read of a
/// part of a large blob costs when the only API is "decode all of it".
#[test]
#[ignore = "review benchmark: run explicitly with --ignored --nocapture"]
fn review_blob_read_by_size_and_ranged_reads() {
    let dir = TempDir::new("review-blob-read");
    let store = BlobStore::open(dir.path()).unwrap();
    let line = b"export const value = computeSomething(input, options);\n";
    let mut rng = XorShift(0x0bad_cafe_dead_beef);
    // Source-like text: lines with a varying token, so zstd has work to do.
    let text = |len: usize, rng: &mut XorShift| -> Vec<u8> {
        let mut out = Vec::with_capacity(len + 80);
        while out.len() < len {
            out.extend_from_slice(format!("{:x} ", rng.next() & 0xffff).as_bytes());
            out.extend_from_slice(line);
        }
        out.truncate(len);
        out
    };
    let sizes = [48usize, 1 << 10, 4 << 10, 64 << 10, 1 << 20, 16 << 20];
    let contents: Vec<Vec<u8>> = sizes.iter().map(|&len| text(len, &mut rng)).collect();
    let ids: Vec<ContentId> = contents.iter().map(|c| content_id(c, false)).collect();
    let mut batch = store.batch().unwrap();
    for (id, content) in ids.iter().zip(&contents) {
        batch.add(id, content).unwrap();
    }
    batch.commit().unwrap();
    store
        .compact(&CompactOptions { merge_segments_below: 0, ..CompactOptions::default() })
        .unwrap();

    let snapshot = store.snapshot();
    let mut out = Vec::with_capacity(16 << 20);
    for ((&len, id), content) in sizes.iter().zip(&ids).zip(&contents) {
        let reps = ((64 << 20) / len.max(4096)).clamp(4, 200_000);
        let info = snapshot.info(id).unwrap();
        let get = best(5, || {
            for _ in 0..reps {
                snapshot.get(id, &mut out).unwrap();
            }
        }) / reps as f64;
        assert_eq!(&out, content);
        let frame_only = best(5, || {
            for _ in 0..reps {
                black_box(snapshot.frame(id).unwrap().as_bytes().len());
            }
        }) / reps as f64;
        let frame = snapshot.frame(id).unwrap();
        let decode_only = best(5, || {
            for _ in 0..reps {
                frame.decode_into(&mut out).unwrap();
            }
        }) / reps as f64;
        let what = format!(
            "{len} byte blob, stored {} bytes, compressed={}; min of 5 x {reps}",
            info.stored_len, info.compressed
        );
        result(&format!("blob.get.{len}"), get * 1e6, "us/op", &what);
        result(
            &format!("blob.get.{len}.index_and_checksum"),
            frame_only * 1e6,
            "us/op",
            &format!("{what}; BlobSnapshot::frame alone"),
        );
        result(
            &format!("blob.get.{len}.decode"),
            decode_only * 1e6,
            "us/op",
            &format!("{what}; Frame::decode_into alone"),
        );
        result(&format!("blob.get.{len}.throughput"), len as f64 / get / 1e6, "MB/s", &what);
    }

    // A FUSE READ asks for at most 128 KiB (1 MiB with max_pages raised).
    // The store has no ranged read, so a caller without its own cache
    // decodes the whole blob for each request.
    let id = &ids[5];
    let len = sizes[5];
    let whole = best(3, || snapshot.get(id, &mut out).unwrap());
    for chunk in [128usize << 10, 1 << 20] {
        let requests = len.div_ceil(chunk);
        let chunked = best(3, || {
            let mut sum = 0u64;
            for request in 0..requests {
                snapshot.get(id, &mut out).unwrap();
                let at = request * chunk;
                sum += u64::from(out[at]) + out[at..(at + chunk).min(len)].len() as u64;
            }
            black_box(sum);
        });
        result(
            &format!("blob.sequential_read.16MiB.by_{}KiB", chunk >> 10),
            chunked * 1e3,
            "ms",
            &format!(
                "{requests} requests each decoding the whole blob; one whole get is {:.2} ms; ratio {:.0}x",
                whole * 1e3,
                chunked / whole
            ),
        );
    }

    // The repair: the same sequential read through `read_range`, which
    // decodes only the chunks a request touches. The whole-blob loop above
    // stays as the control arm.
    for chunk in [128usize << 10, 1 << 20] {
        let requests = len.div_ceil(chunk);
        let mut request_buf = vec![0u8; chunk];
        let ranged = best(3, || {
            let mut sum = 0u64;
            for request in 0..requests {
                let at = request * chunk;
                let read = snapshot.read_range(id, at as u64, &mut request_buf).unwrap();
                sum += u64::from(request_buf[0]) + read as u64;
            }
            black_box(sum);
        });
        // What was read is the content.
        let read = snapshot.read_range(id, (len - chunk) as u64, &mut request_buf).unwrap();
        assert!(request_buf[..read] == contents[5][len - chunk..]);
        result(
            &format!("blob.sequential_read.16MiB.read_range.by_{}KiB", chunk >> 10),
            ranged * 1e3,
            "ms",
            &format!(
                "{requests} requests through BlobSnapshot::read_range; one whole get is {:.2} ms; ratio {:.2}x",
                whole * 1e3,
                ranged / whole
            ),
        );
    }
    let mut request_buf = vec![0u8; 128 << 10];
    let mut rng = XorShift(0x5151_5151_0000_ffff);
    let offsets: Vec<u64> =
        (0..2000).map(|_| (rng.next() % (len - request_buf.len())) as u64 & !0xfff).collect();
    let random = best(5, || {
        for &offset in &offsets {
            black_box(snapshot.read_range(id, offset, &mut request_buf).unwrap());
        }
    }) / offsets.len() as f64;
    result(
        "blob.read_range.16MiB.random_128KiB",
        random * 1e6,
        "us/op",
        "one 128 KiB request at a random page-aligned offset of the 16 MiB blob; min of 5 x 2000",
    );

    // Adding a blob the store already holds: the duplicate check reads and
    // checksums the stored frame (`holds_intact`), so its cost grows with
    // the blob, where `contains` is one index search.
    let contains = best(5, || {
        for _ in 0..1000 {
            black_box(snapshot.contains(id));
        }
    }) / 1000.0;
    let content = &contents[5];
    let dup = best(5, || {
        let mut batch = store.batch().unwrap();
        assert!(!batch.add(id, content).unwrap());
        batch.commit().unwrap();
    });
    result(
        "blob.add_duplicate.16MiB",
        dup * 1e6,
        "us/op",
        &format!(
            "BlobBatch::add of a held 16 MiB blob; contains() of the same id is {:.3} us; ratio {:.0}x",
            contains * 1e6,
            dup / contains
        ),
    );
}

/// One million small blobs: insert rate, bytes of overhead per blob, open
/// time with and without an index run, misses across unindexed segments,
/// and the cost of the index rebuild that `compact` always does in full.
#[test]
#[ignore = "review benchmark: run explicitly with --ignored --nocapture"]
fn review_blob_store_at_one_million_blobs() {
    const BLOBS: usize = 1_000_000;
    const PER_BATCH: usize = 10_000;
    let dir = TempDir::new("review-blob-1m");
    let store = BlobStore::open(dir.path()).unwrap();
    let content = |i: usize| format!("blob number {i:>12}\n").into_bytes();
    let ids: Vec<ContentId> = (0..BLOBS).map(|i| content_id(&content(i), false)).collect();
    let content_bytes: usize = (0..BLOBS).map(|i| content(i).len()).sum();
    let shape = format!("{BLOBS} blobs of 25 bytes, batches of {PER_BATCH}");

    let start = Instant::now();
    for (batch_index, chunk) in ids.chunks(PER_BATCH).enumerate() {
        let mut batch = store.batch().unwrap();
        for (i, id) in chunk.iter().enumerate() {
            batch.add(id, &content(batch_index * PER_BATCH + i)).unwrap();
        }
        batch.commit().unwrap();
    }
    let took = start.elapsed().as_secs_f64();
    result("blob.insert.small", BLOBS as f64 / took, "blobs/s", &shape);
    let stats = store.stats();
    result(
        "blob.overhead_per_blob.unindexed",
        (stats.file_bytes as f64 - content_bytes as f64) / BLOBS as f64,
        "bytes/blob",
        &format!("{shape}; file bytes beyond content, {} segments, no index run", stats.segments),
    );

    let absent: Vec<ContentId> = (0..4096).map(|i| ContentId::Blob(absent_oid(i))).collect();
    let mut rng = XorShift(0x7777_1234_4321_7777);
    let probes: Vec<usize> = (0..200_000).map(|_| rng.next() % BLOBS).collect();
    let measure = |label: &str, store: &BlobStore| {
        let snapshot = store.snapshot();
        let miss = best(5, || {
            let mut found = 0u64;
            for id in &absent {
                found += u64::from(snapshot.contains(id));
            }
            black_box(found);
        }) / absent.len() as f64;
        result(&format!("blob.contains.miss.{label}"), miss * 1e9, "ns/op", &shape);
        let hit = best(5, || {
            let mut found = 0u64;
            for &i in &probes {
                found += u64::from(snapshot.contains(&ids[i]));
            }
            black_box(found);
        }) / probes.len() as f64;
        result(&format!("blob.contains.hit.{label}"), hit * 1e9, "ns/op", &shape);
        let mut out = Vec::with_capacity(64);
        let get = best(5, || {
            for &i in &probes {
                snapshot.get(&ids[i], &mut out).unwrap();
            }
        }) / probes.len() as f64;
        result(&format!("blob.get.hit.{label}"), get * 1e9, "ns/op", &shape);
    };
    measure("100_unindexed_segments", &store);
    drop(store);
    let open = best(5, || {
        black_box(BlobStore::open(dir.path()).unwrap().stats());
    });
    result(
        "blob.open.100_segments.no_index",
        open * 1e3,
        "ms",
        &format!("{shape}; warm page cache"),
    );

    let store = BlobStore::open(dir.path()).unwrap();
    let rebuild = best(1, || {
        store
            .compact(&CompactOptions { merge_segments_below: 0, ..CompactOptions::default() })
            .unwrap();
    });
    result(
        "blob.compact.index_only",
        rebuild * 1e3,
        "ms",
        &format!("{shape}; full index rebuild, the only kind there is"),
    );
    let stats = store.stats();
    result(
        "blob.overhead_per_blob.indexed",
        (stats.file_bytes as f64 - content_bytes as f64) / BLOBS as f64,
        "bytes/blob",
        &format!("{shape}; file bytes beyond content, with the index run"),
    );
    measure("indexed", &store);

    // One more small batch, then the rebuild again: the cost of indexing
    // 10 new blobs is the cost of indexing all of them.
    let mut batch = store.batch().unwrap();
    for i in 0..10 {
        let extra = format!("extra {i}\n").into_bytes();
        batch.add(&content_id(&extra, false), &extra).unwrap();
    }
    batch.commit().unwrap();
    let again = best(1, || {
        store
            .compact(&CompactOptions { merge_segments_below: 0, ..CompactOptions::default() })
            .unwrap();
    });
    result(
        "blob.compact.index_only.after_10_new_blobs",
        again * 1e3,
        "ms",
        &format!("{shape}; full rebuild (BlobStore::compact) after a batch of 10 blobs"),
    );

    // The repair: the same step through the tiered compaction, which
    // indexes the new segment and leaves the large index run alone. The
    // full rebuild above stays as the control arm.
    let mut tiered_ms = Vec::new();
    let mut tiered_slots = 0;
    for round in 0..5 {
        let mut batch = store.batch().unwrap();
        for i in 0..10 {
            let extra = format!("tiered {round} {i}\n").into_bytes();
            batch.add(&content_id(&extra, false), &extra).unwrap();
        }
        batch.commit().unwrap();
        let start = Instant::now();
        let report = store
            .compact_tiered(&CompactOptions {
                merge_segments_below: 0,
                ..CompactOptions::default()
            })
            .unwrap();
        tiered_ms.push(start.elapsed().as_secs_f64() * 1e3);
        tiered_slots = tiered_slots.max(report.indexed_blobs);
    }
    tiered_ms.sort_by(f64::total_cmp);
    let tiered_stats = store.stats();
    result(
        "blob.compact_tiered.after_10_new_blobs",
        tiered_ms[0],
        "ms",
        &format!(
            "{shape}; BlobStore::compact_tiered after a batch of 10 blobs, min of 5 (max {:.2} ms); at most {tiered_slots} slots written per call; {} index runs afterwards; ratio to the full rebuild {:.4}",
            tiered_ms[4],
            tiered_stats.index_runs,
            tiered_ms[0] / (again * 1e3)
        ),
    );
    measure(&format!("{}_index_runs", tiered_stats.index_runs), &store);
    drop(store);
    let open = best(5, || {
        black_box(BlobStore::open(dir.path()).unwrap().stats());
    });
    result(
        "blob.open.101_segments.indexed",
        open * 1e3,
        "ms",
        &format!("{shape}; warm page cache; open checksums every footer and the index run"),
    );
}

/// The bulk path: batch insert of source-sized blobs.
#[test]
#[ignore = "review benchmark: run explicitly with --ignored --nocapture"]
fn review_blob_batch_insert() {
    const BLOBS: usize = 20_000;
    let contents: Vec<Vec<u8>> = (0..BLOBS).map(|i| synthetic_blob(i as u64 + 1, 8_000)).collect();
    let ids: Vec<ContentId> = contents.iter().map(|c| content_id(c, false)).collect();
    let bytes: usize = contents.iter().map(Vec::len).sum();
    let shape = format!("{BLOBS} blobs, {bytes} content bytes");

    let dir = TempDir::new("review-blob-bulk");
    let store = BlobStore::open(&dir.join("a")).unwrap();
    let start = Instant::now();
    let mut batch = store.batch().unwrap();
    for (id, content) in ids.iter().zip(&contents) {
        batch.add(id, content).unwrap();
    }
    batch.commit().unwrap();
    let took = start.elapsed().as_secs_f64();
    result("blob.batch_insert", bytes as f64 / took / 1e6, "MB/s", &format!("{shape}; one batch"));
    result(
        "blob.batch_insert.blobs",
        BLOBS as f64 / took,
        "blobs/s",
        &format!("{shape}; one batch"),
    );
}

/// What the stat contract costs per file next to the store work it rides
/// on: the mount's LOOKUP (tree lookup + inode number) and the index
/// writer's stat words, with BLAKE3 as specified and with the same bytes
/// through xxh3-128 as a yardstick for a non-cryptographic hash.
#[test]
#[ignore = "review benchmark: run explicitly with --ignored --nocapture"]
fn review_inode_hash_cost_next_to_a_lookup() {
    use hr_core::{IndexStat, Owner, PathHash};
    use xxhash_rust::xxh3::xxh3_128;

    let dir = TempDir::new("review-ino");
    let store = TreeStore::open(dir.path()).unwrap();
    let trees: Vec<Tree> = (0..256u64).map(|i| synthetic_tree(i + 77, 50)).collect();
    let mut batch = store.batch().unwrap();
    for tree in &trees {
        batch.add(&tree.record()).unwrap();
    }
    batch.commit().unwrap();
    let mut rng = XorShift(0x5151_5151_0101_0101);
    let queries: Vec<(usize, usize)> =
        (0..LOOKUPS).map(|_| (rng.next() % 256, rng.next() % 50)).collect();
    let dir_hashes: Vec<PathHash> =
        (0..256).map(|i| PathHash::of_path(format!("src/dir{i}").as_bytes())).collect();
    let owner = Owner { uid: 1000, gid: 1000 };
    let snapshot = store.snapshot();
    let name_of = |tree: usize, entry: usize| {
        let tree = &trees[tree];
        tree.entries[entry % tree.entries.len()].as_ref().name()
    };

    let lookup_only = best(7, || {
        let mut sum = 0u64;
        for &(tree, entry) in &queries {
            let found = snapshot.lookup(&trees[tree].oid, name_of(tree, entry)).unwrap().unwrap();
            sum = sum.wrapping_add(found.size());
        }
        black_box(sum);
    }) * 1e9
        / LOOKUPS as f64;
    let lookup_and_ino = best(7, || {
        let mut sum = 0u64;
        for &(tree, entry) in &queries {
            let found = snapshot.lookup(&trees[tree].oid, name_of(tree, entry)).unwrap().unwrap();
            // What the mount adds to answer LOOKUP for a file: the inode
            // number. Trees and gitlinks have none here and count as 0.
            sum = sum.wrapping_add(found.file_ino(owner, &dir_hashes[tree]).unwrap_or(0));
        }
        black_box(sum);
    }) * 1e9
        / LOOKUPS as f64;
    let lookup_and_index_stat = best(7, || {
        let mut sum = 0u64;
        for &(tree, entry) in &queries {
            let found = snapshot.lookup(&trees[tree].oid, name_of(tree, entry)).unwrap().unwrap();
            sum = sum.wrapping_add(
                IndexStat::for_entry(&found, &dir_hashes[tree], owner)
                    .map_or(0, |s| u64::from(s.ino)),
            );
        }
        black_box(sum);
    }) * 1e9
        / LOOKUPS as f64;
    // The same key material (16-byte directory hash, name, content id,
    // type byte) through one xxh3-128 call.
    let lookup_and_xxh3 = best(7, || {
        let mut sum = 0u64;
        let mut key = [0u8; 16 + 255 + 33 + 1];
        for &(tree, entry) in &queries {
            let name = name_of(tree, entry);
            let found = snapshot.lookup(&trees[tree].oid, name).unwrap().unwrap();
            key[..16].copy_from_slice(dir_hashes[tree].as_bytes());
            let mut at = 16;
            key[at..at + name.len()].copy_from_slice(name);
            at += name.len();
            key[at..at + 20].copy_from_slice(found.oid().as_bytes());
            at += 20;
            key[at] = b'r';
            #[allow(clippy::cast_possible_truncation)]
            let low = xxh3_128(&key[..=at]) as u64;
            sum = sum.wrapping_add(low);
        }
        black_box(sum);
    }) * 1e9
        / LOOKUPS as f64;
    let what = "256 trees x 50 entries, cache resident, min of 7";
    result("lookup.tree_only", lookup_only, "ns/op", what);
    result(
        "lookup.tree_plus_file_ino",
        lookup_and_ino,
        "ns/op",
        &format!(
            "{what}; hashing adds {:.0} ns ({:.1}x the lookup)",
            lookup_and_ino - lookup_only,
            lookup_and_ino / lookup_only
        ),
    );
    result(
        "lookup.tree_plus_index_stat",
        lookup_and_index_stat,
        "ns/op",
        &format!("{what}; IndexStat::for_entry adds {:.0} ns", lookup_and_index_stat - lookup_only),
    );
    result(
        "lookup.tree_plus_xxh3_128",
        lookup_and_xxh3,
        "ns/op",
        &format!(
            "{what}; one xxh3-128 over the same key bytes adds {:.0} ns",
            lookup_and_xxh3 - lookup_only
        ),
    );

    // SHA-1 speed of the crate's hasher (sha1 0.10): bounds insert,
    // import and verify.
    let content: Vec<u8> =
        (0..(64usize << 20)).map(|i| (i.wrapping_mul(31) >> 3).to_le_bytes()[0]).collect();
    let like = ContentId::Blob(Oid::ZERO);
    let secs = best(3, || {
        black_box(hr_store::content_id_of(&like, &content));
    });
    result(
        "sha1.git_blob.64MiB",
        content.len() as f64 / secs / 1e6,
        "MB/s",
        "hr_store::content_id_of, min of 3",
    );
}
