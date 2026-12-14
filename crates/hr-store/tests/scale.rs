//! Scale test and micro-benchmarks: 1,000,000 tree entries and 100,000
//! blobs through both stores.
//!
//! Ignored by default: it writes about half a gigabyte and takes a minute.
//! It needs no benchmark framework and can be collected on any machine:
//!
//! ```sh
//! cargo test -p hr-store --release --test scale -- --ignored --nocapture
//! ```
//!
//! Each line it prints is `RESULT <metric> <value> <unit> <conditions>`.
//! Wall-clock numbers taken on a busy machine are indications, never
//! thresholds (R-PERF-QUIET-MACHINE-FOR-TIME); the load average is part of
//! every line for that reason. Byte counts and record counts are exact.

// Benchmark helpers outside `#[test]` functions may unwrap too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::hint::black_box;
use std::time::Instant;

use hr_core::ContentId;
use hr_store::{BlobStore, CompactOptions, TreeStore};

use common::{TempDir, Tree, content_id, synthetic_blob, synthetic_tree};

const TREES: usize = 20_000;
const ENTRIES_PER_TREE: usize = 50;
const TREES_PER_BATCH: usize = 500;
const BLOBS: usize = 100_000;
const BLOBS_PER_BATCH: usize = 1_000;
const BLOB_MAX_LEN: usize = 8_000;
const LOOKUPS: usize = 1_000_000;
const BLOB_READS: usize = 100_000;

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 >> 16).unwrap()
    }
}

/// The one-minute load average, because a wall-clock number taken on a
/// busy machine must say so.
fn load_average() -> String {
    if let Ok(text) = std::fs::read_to_string("/proc/loadavg") {
        return text.split(' ').next().unwrap_or("unknown").to_owned();
    }
    // macOS has no /proc; `sysctl -n vm.loadavg` prints `{ 1.23 4.56 7.89 }`.
    std::process::Command::new("sysctl")
        .args(["-n", "vm.loadavg"])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| text.split_whitespace().nth(1).map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Resident memory of this process in bytes, as `ps` reports it.
fn resident_bytes() -> u64 {
    let pid = std::process::id().to_string();
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map_or(0, |kib| kib * 1024)
}

fn conditions(what: &str) -> String {
    let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
    format!(
        "{what}; {} {}, {profile} profile, 1 thread, load {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        load_average()
    )
}

fn result(metric: &str, value: f64, unit: &str, what: &str) {
    println!("RESULT {metric} {value:.2} {unit} {}", conditions(what));
}

fn seconds(start: Instant) -> f64 {
    start.elapsed().as_secs_f64()
}

/// Rounds of each repeated measurement. The minimum is reported: on a
/// machine that runs other work it is the least disturbed round.
const ROUNDS: usize = 5;

/// Runs `body` [`ROUNDS`] times and returns the shortest and the median
/// duration in seconds.
fn rounds(mut body: impl FnMut()) -> (f64, f64) {
    let mut times: Vec<f64> = (0..ROUNDS)
        .map(|_| {
            let start = Instant::now();
            body();
            seconds(start)
        })
        .collect();
    times.sort_by(f64::total_cmp);
    (times[0], times[ROUNDS / 2])
}

/// Prints a per-operation time measured over `ops` operations per round.
fn result_per_op(
    metric: &str,
    (min, median): (f64, f64),
    ops: usize,
    scale: f64,
    unit: &str,
    what: &str,
) {
    let per = |seconds: f64| seconds * scale / ops as f64;
    let what = format!("{what}; min of {ROUNDS} rounds of {ops} ops, median {:.2}", per(median));
    result(metric, per(min), unit, &what);
}

#[test]
#[ignore = "scale benchmark: run explicitly with --ignored --nocapture"]
fn tree_store_at_one_million_entries() {
    let dir = TempDir::new("scale-tree");
    let trees: Vec<Tree> = (0..TREES).map(|i| synthetic_tree(i as u64, ENTRIES_PER_TREE)).collect();
    let records: Vec<Vec<u8>> = trees.iter().map(Tree::record).collect();
    let entries: usize = trees.iter().map(|tree| tree.entries.len()).sum();
    let record_bytes: usize = records.iter().map(Vec::len).sum();
    let shape = format!(
        "{TREES} trees, {entries} entries, {record_bytes} record bytes, batches of {TREES_PER_BATCH} trees"
    );

    let store = TreeStore::open(dir.path()).unwrap();
    let start = Instant::now();
    for batch in records.chunks(TREES_PER_BATCH) {
        let mut writer = store.batch().unwrap();
        for record in batch {
            writer.add(record).unwrap();
        }
        writer.commit().unwrap();
        store.compact_tiered().unwrap();
    }
    let took = seconds(start);
    result(
        "hr_store.tree.insert",
        entries as f64 / took,
        "entries/s",
        &format!("{shape}; verify + write + sync per batch + tiered compaction after each"),
    );
    result("hr_store.tree.insert_records", TREES as f64 / took, "records/s", &shape);
    let stats = store.stats();
    result("hr_store.tree.runs_after_tiered", stats.runs as f64, "runs", &shape);
    result("hr_store.tree.bytes", stats.bytes as f64, "bytes", &format!("{shape}; all run files"));

    // Lookups against the tiered runs, then against one run. The first
    // pass over a store reads every record for the first time in this
    // process and so includes the full check of each; it runs once.
    let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
    let queries: Vec<(usize, usize)> =
        (0..LOOKUPS).map(|_| (rng.next() % TREES, rng.next() % ENTRIES_PER_TREE)).collect();
    // The same number of lookups over 256 trees: about 0.7 MB of records,
    // which stay in the CPU cache, so this shows the cost of the search
    // itself and the wide set shows the cost of memory.
    let hot: Vec<(usize, usize)> =
        queries.iter().map(|&(tree, entry)| (tree % 256, entry)).collect();
    let lookup_pass = |store: &TreeStore, queries: &[(usize, usize)]| {
        let snapshot = store.snapshot();
        let mut found = 0u64;
        for &(tree, entry) in queries {
            let tree = &trees[tree];
            let name = tree.entries[entry % tree.entries.len()].as_ref().name();
            found += snapshot.lookup(&tree.oid, name).unwrap().unwrap().size() & 1;
        }
        black_box(found);
    };
    let lookup_all = |store: &TreeStore, label: &str, runs: usize| {
        let start = Instant::now();
        lookup_pass(store, &queries);
        result(
            &format!("hr_store.tree.lookup.{label}.first"),
            seconds(start) * 1e9 / LOOKUPS as f64,
            "ns/op",
            &format!(
                "{shape}; {LOOKUPS} random (tree, name) lookups over all trees, {runs} runs, first read of every record with its full check, one pass"
            ),
        );
        result_per_op(
            &format!("hr_store.tree.lookup.{label}.wide"),
            rounds(|| lookup_pass(store, &queries)),
            LOOKUPS,
            1e9,
            "ns/op",
            &format!(
                "{shape}; random (tree, name) lookups over all trees (56 MB of records, memory bound), {runs} runs"
            ),
        );
        result_per_op(
            &format!("hr_store.tree.lookup.{label}.hot"),
            rounds(|| lookup_pass(store, &hot)),
            LOOKUPS,
            1e9,
            "ns/op",
            &format!(
                "{shape}; random (tree, name) lookups over 256 trees (cache resident), {runs} runs"
            ),
        );
    };
    lookup_all(&store, "tiered", stats.runs);
    let start = Instant::now();
    let report = store.compact_all().unwrap();
    result(
        "hr_store.tree.compact_all",
        seconds(start) * 1e3,
        "ms",
        &format!("{shape}; {} runs into one, {} bytes", report.merged_runs, report.bytes_after),
    );
    lookup_all(&store, "one_run", 1);

    // A snapshot per call, as a mount takes one per request.
    let get_pass = |queries: &[(usize, usize)]| {
        let mut found = 0u64;
        for &(tree, _) in queries {
            found += store.snapshot().get(&trees[tree].oid).unwrap().len() as u64;
        }
        black_box(found);
    };
    result_per_op(
        "hr_store.tree.get.wide",
        rounds(|| get_pass(&queries)),
        LOOKUPS,
        1e9,
        "ns/op",
        &format!("{shape}; snapshot + get per call over all trees, 1 run"),
    );
    result_per_op(
        "hr_store.tree.get.hot",
        rounds(|| get_pass(&hot)),
        LOOKUPS,
        1e9,
        "ns/op",
        &format!("{shape}; snapshot + get per call over 256 trees, 1 run"),
    );

    // Reading every entry of every tree: a full recursive listing.
    let snapshot = store.snapshot();
    let start = Instant::now();
    let mut total = 0u64;
    for tree in &trees {
        for entry in snapshot.get(&tree.oid).unwrap().iter() {
            total += entry.unwrap().size();
        }
    }
    black_box(total);
    result(
        "hr_store.tree.iterate",
        seconds(start) * 1e9 / entries as f64,
        "ns/entry",
        &format!("{shape}; every entry of every tree"),
    );
    let start = Instant::now();
    assert_eq!(snapshot.verify().unwrap(), TREES as u64);
    result(
        "hr_store.tree.verify",
        seconds(start) * 1e3,
        "ms",
        &format!("{shape}; checksum, encoding and git hash of every record"),
    );
    drop(snapshot);
    drop(store);

    let rss_before = resident_bytes();
    let start = Instant::now();
    let store = TreeStore::open(dir.path()).unwrap();
    result(
        "hr_store.tree.open",
        seconds(start) * 1e6,
        "us",
        &format!("{shape}; 1 run, index checksum verified, page cache warm"),
    );
    assert!(store.contains(&trees[0].oid));
    result(
        "hr_store.tree.open.resident",
        (resident_bytes().saturating_sub(rss_before)) as f64,
        "bytes",
        &format!(
            "{shape}; growth of resident memory across the open (the mapped index pages it checked)"
        ),
    );
}

#[test]
#[ignore = "scale benchmark: run explicitly with --ignored --nocapture"]
fn blob_store_at_one_hundred_thousand_blobs() {
    let dir = TempDir::new("scale-blob");
    let store = BlobStore::open(dir.path()).unwrap();
    let mut ids: Vec<ContentId> = Vec::with_capacity(BLOBS);
    let mut real_bytes = 0u64;
    let mut insert_seconds = 0.0;
    // Content is generated batch by batch so that the test never holds
    // the whole corpus; generation is not timed.
    for batch in 0..BLOBS / BLOBS_PER_BATCH {
        let contents: Vec<Vec<u8>> = (0..BLOBS_PER_BATCH)
            .map(|i| synthetic_blob((batch * BLOBS_PER_BATCH + i) as u64, BLOB_MAX_LEN))
            .collect();
        let batch_ids: Vec<ContentId> = contents.iter().map(|c| content_id(c, false)).collect();
        let start = Instant::now();
        let mut writer = store.batch().unwrap();
        for (id, content) in batch_ids.iter().zip(&contents) {
            writer.add(id, content).unwrap();
        }
        writer.commit().unwrap();
        insert_seconds += seconds(start);
        real_bytes += contents.iter().map(|c| c.len() as u64).sum::<u64>();
        ids.extend(batch_ids);
    }
    let shape = format!(
        "{BLOBS} blobs, {real_bytes} content bytes (one third incompressible), batches of {BLOBS_PER_BATCH}"
    );
    result(
        "hr_store.blob.insert",
        BLOBS as f64 / insert_seconds,
        "blobs/s",
        &format!("{shape}; SHA-1 + zstd -3 + write + sync per batch"),
    );
    result("hr_store.blob.insert_bytes", real_bytes as f64 / 1e6 / insert_seconds, "MB/s", &shape);
    let stats = store.stats();
    result("hr_store.blob.stored_bytes", stats.stored_bytes as f64, "bytes", &shape);
    result(
        "hr_store.blob.file_bytes",
        stats.file_bytes as f64,
        "bytes",
        &format!("{shape}; {} segments, no index run", stats.segments),
    );

    let mut rng = XorShift(0x2545_f491_4f6c_dd1d);
    let queries: Vec<usize> = (0..BLOB_READS).map(|_| rng.next() % BLOBS).collect();
    let read_all = |store: &BlobStore, metric: &str, what: &str| {
        let mut out = Vec::with_capacity(BLOB_MAX_LEN + 64);
        let snapshot = store.snapshot();
        let mut bytes = 0u64;
        let times = rounds(|| {
            bytes = 0;
            for &query in &queries {
                snapshot.get(&ids[query], &mut out).unwrap();
                bytes += out.len() as u64;
            }
        });
        let what = format!("{shape}; {what}, mean {} bytes", bytes / BLOB_READS as u64);
        result_per_op(metric, times, BLOB_READS, 1e6, "us/op", &what);
        result(&format!("{metric}.bytes"), bytes as f64 / 1e6 / times.0, "MB/s", &what);
    };
    let contains_all = |store: &BlobStore, metric: &str, what: &str| {
        let snapshot = store.snapshot();
        let times = rounds(|| {
            let mut found = 0usize;
            for &query in &queries {
                found += usize::from(snapshot.contains(&ids[query]));
            }
            assert_eq!(found, BLOB_READS);
        });
        result_per_op(metric, times, BLOB_READS, 1e9, "ns/op", &format!("{shape}; {what}"));
    };
    let unindexed = format!(
        "{BLOB_READS} random blobs, {} unindexed segments searched newest first",
        stats.segments
    );
    contains_all(&store, "hr_store.blob.contains.unindexed", &unindexed);
    read_all(&store, "hr_store.blob.read.unindexed", &unindexed);

    let start = Instant::now();
    let report = store
        .compact(&CompactOptions { merge_segments_below: 0, target_segment_bytes: 0 })
        .unwrap();
    result(
        "hr_store.blob.compact.index_only",
        seconds(start) * 1e3,
        "ms",
        &format!("{shape}; one index run over {} blobs", report.indexed_blobs),
    );
    let indexed = format!("{BLOB_READS} random blobs, one index run, {} segments", stats.segments);
    contains_all(&store, "hr_store.blob.contains.indexed", &indexed);
    read_all(&store, "hr_store.blob.read.indexed", &indexed);

    let start = Instant::now();
    let report = store.compact(&CompactOptions::default()).unwrap();
    let after = store.stats();
    result(
        "hr_store.blob.compact.merge",
        seconds(start) * 1e3,
        "ms",
        &format!(
            "{shape}; {} segments into {}, frames copied without decoding",
            report.merged_segments, report.new_segments
        ),
    );
    read_all(
        &store,
        "hr_store.blob.read.merged",
        &format!("{BLOB_READS} random blobs, one index run, {} segments", after.segments),
    );

    let start = Instant::now();
    assert_eq!(store.snapshot().verify(1).unwrap(), BLOBS as u64);
    result(
        "hr_store.blob.verify",
        seconds(start) * 1e3,
        "ms",
        &format!("{shape}; decode + SHA-1 of every frame"),
    );
    drop(store);

    let rss_before = resident_bytes();
    let start = Instant::now();
    let store = BlobStore::open(dir.path()).unwrap();
    result(
        "hr_store.blob.open",
        seconds(start) * 1e6,
        "us",
        &format!(
            "{shape}; {} segments + index run, all index checksums verified, page cache warm",
            after.segments
        ),
    );
    assert!(store.contains(&ids[0]));
    result(
        "hr_store.blob.open.resident",
        (resident_bytes().saturating_sub(rss_before)) as f64,
        "bytes",
        &format!(
            "{shape}; growth of resident memory across the open (the mapped index pages it checked)"
        ),
    );
    result(
        "hr_store.process.resident",
        resident_bytes() as f64,
        "bytes",
        &format!("{shape}; whole test process after the blob store reopen"),
    );
}
