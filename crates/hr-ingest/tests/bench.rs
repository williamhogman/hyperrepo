//! Micro-benchmarks, printed as `RESULT <metric> <value> <unit>
//! <conditions>` lines. Ignored by default; run with
//!
//! ```sh
//! cargo test -p hr-ingest --release --test bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The repository is synthetic and built by stock git: `HR_INGEST_BENCH_FILES`
//! files (default 20,000) of about 4 kB in directories of 50, then
//! `HR_INGEST_BENCH_COMMITS` commits (default 200) that each change six
//! files and add one, which is the shape of a commit on the monorepo's
//! main branch (store-formats spike: median 9 trees and 6 blobs).
//!
//! Every timed section has a control arm from the same run: stock git
//! reading the same objects (R-PERF-ALWAYS-A-CONTROL-ARM). Wall-clock
//! numbers are indications, not thresholds; the counters next to them are
//! exact. Each store commit syncs its file and its directory, so the
//! per-commit times measure the disk as much as ingest: on macOS a sync
//! is `F_FULLFSYNC`.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fmt::Display;
use std::time::{Duration, Instant};

use hr_core::{Mode, Oid};
use hr_ingest::{IngestOptions, IngestStats, IngestStore, Ingester, LfsPolicy, SourceRepo};

use common::{Change, Repo, content, options, write};

fn env_number(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
}

fn result(metric: &str, value: impl Display, unit: &str, conditions: &str) {
    println!("RESULT hr_ingest.{metric} {value} {unit} {conditions}");
}

fn millis(duration: Duration) -> String {
    format!("{:.3}", duration.as_secs_f64() * 1e3)
}

#[allow(clippy::cast_precision_loss)]
fn rate(count: u64, duration: Duration) -> String {
    format!("{:.0}", count as f64 / duration.as_secs_f64())
}

/// One-minute load average, for the conditions of every wall-clock line
/// (R-PERF-QUIET-MACHINE-FOR-TIME): the first field `uptime` prints after
/// "load average".
fn load_average() -> String {
    let output = std::process::Command::new("uptime").output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.rsplit("load average")
        .next()
        .and_then(|rest| {
            rest.split(|c: char| !(c.is_ascii_digit() || c == '.' || c == ','))
                .find(|field| !field.is_empty())
        })
        .unwrap_or("unknown")
        .replace(',', ".")
}

/// The smallest of `rounds` timings of `f`, with the value of the last.
fn best<T>(rounds: usize, mut f: impl FnMut(usize) -> T) -> (Duration, T) {
    let mut best: Option<(Duration, T)> = None;
    for round in 0..rounds {
        let started = Instant::now();
        let value = f(round);
        let elapsed = started.elapsed();
        if best.as_ref().is_none_or(|(fastest, _)| elapsed < *fastest) {
            best = Some((elapsed, value));
        } else if let Some((_, kept)) = best.as_mut() {
            *kept = value;
        }
    }
    best.unwrap()
}

fn percentile(sorted: &[Duration], percent: usize) -> Duration {
    sorted[(sorted.len() * percent / 100).min(sorted.len() - 1)]
}

fn file_path(index: usize) -> String {
    format!("top{:02}/mid{:02}/file{index:06}.rs", index % 40, (index / 40) % 10)
}

/// File content of a size distribution with a long tail, like source
/// files: most around 2 kB, some 30 kB, a few 300 kB.
fn file_content(seed: u64) -> Vec<u8> {
    let len = match seed % 100 {
        0 => 300_000,
        1..=5 => 30_000,
        _ => 400 + (seed % 37) as usize * 100,
    };
    content(seed, len)
}

#[test]
#[ignore = "benchmark: prints RESULT lines, run explicitly"]
fn ingest_benchmarks() {
    // The test harness prints the test's name without a newline; start
    // the RESULT lines on a line of their own.
    println!();
    let files = env_number("HR_INGEST_BENCH_FILES", 20_000);
    let commit_count = env_number("HR_INGEST_BENCH_COMMITS", 200);
    let threads = IngestOptions::default().threads;
    let repo = Repo::init("bench");
    let mut history: Vec<Vec<Change>> =
        vec![(0..files).map(|i| write(file_path(i), file_content(i as u64))).collect()];
    for step in 0..commit_count {
        let mut changes: Vec<Change> = (0..6)
            .map(|k| {
                let index = (step * 7919 + k * 104_729) % files;
                write(file_path(index), file_content((files + step * 6 + k) as u64 * 7 + 1))
            })
            .collect();
        changes.push(write(file_path(files + step), file_content((step * 13 + 2) as u64)));
        history.push(changes);
    }
    let commits = repo.commit_all(&history);
    drop(history);
    // One pack with deltas, as a mirror that fetched and repacked has.
    repo.git(&["repack", "-a", "-d", "-q"], b"");
    let (base, tip) = (commits[0], commits[commit_count]);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let load = load_average();
    let host = format!(
        "{} {}, {} cores, load {load}, release={}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
        !cfg!(debug_assertions),
    );
    let mut store_number = 0;
    let mut new_store = || {
        store_number += 1;
        IngestStore::open(&repo.beside(&format!("store-{store_number}")), LfsPolicy::Pointer)
            .unwrap()
    };

    // The whole tree of one commit into an empty store.
    let listing = repo.ls_tree(&tip);
    let blob_oids: Vec<Oid> = {
        let mut seen = std::collections::HashSet::new();
        listing
            .iter()
            .filter(|l| !matches!(l.mode, Mode::Tree | Mode::Gitlink) && seen.insert(l.oid))
            .map(|l| l.oid)
            .collect()
    };
    let mut full = IngestStats::default();
    for thread_count in [1, threads] {
        let (elapsed, stats) = best(3, |_| {
            let store = new_store();
            Ingester::new(&source, &store, options(thread_count)).ingest_commit(&tip).unwrap()
        });
        let conditions = format!(
            "whole commit into an empty store: {} trees, {} blobs, {} content bytes, \
             {thread_count} thread(s), min of 3, warm page cache, {host}",
            stats.trees_read, stats.blobs_read, stats.blob_bytes
        );
        result(&format!("full.t{thread_count}.time"), millis(elapsed), "ms", &conditions);
        result(
            &format!("full.t{thread_count}.objects_per_s"),
            rate(stats.objects_read(), elapsed),
            "objects/s",
            &conditions,
        );
        result(
            &format!("full.t{thread_count}.mb_per_s"),
            rate(stats.blob_bytes / 1_000_000, elapsed),
            "MB/s",
            &conditions,
        );
        full = stats;
    }
    result("full.tree_record_bytes", full.tree_record_bytes, "bytes", "exact");
    result("full.stored_bytes", full.stored_bytes, "bytes", "exact: blob frames, zstd level 3");
    // Control: stock git lists the same tree with sizes and reads the
    // same blobs, in two processes, without storing anything.
    let (elapsed, _) = best(3, |_| repo.ls_tree(&tip).len());
    result(
        "control.git_ls_tree_sizes.time",
        millis(elapsed),
        "ms",
        &format!(
            "git ls-tree -r -t -l -z of the same commit, {} lines, min of 3, {host}",
            listing.len()
        ),
    );
    let (elapsed, bytes) = best(3, |_| {
        let request: String = blob_oids.iter().map(|oid| format!("{oid}\n")).collect();
        repo.git(&["cat-file", "--batch", "--buffer"], request.as_bytes()).len()
    });
    result(
        "control.git_cat_file_batch.time",
        millis(elapsed),
        "ms",
        &format!(
            "git cat-file --batch --buffer of the same {} blobs ({bytes} bytes of output), \
             1 process, min of 3, {host}",
            blob_oids.len()
        ),
    );

    // A commit after its parent, one at a time: what a server does for
    // each push to main.
    let store = new_store();
    let mut ingester = Ingester::new(&source, &store, options(threads));
    ingester.ingest_commit(&base).unwrap();
    let mut times = Vec::new();
    let mut total = IngestStats::default();
    for commit in &commits[1..] {
        let stats = ingester.ingest_commit(commit).unwrap();
        times.push(stats.elapsed);
        total.add(&stats);
    }
    times.sort();
    let conditions = format!(
        "{commit_count} commits, each after its parent, one call each: mean {:.1} trees and \
         {:.1} blobs read per commit, {threads} thread(s) allowed, {host}",
        total.trees_read as f64 / commit_count as f64,
        total.blobs_read as f64 / commit_count as f64,
    );
    for percent in [50, 99] {
        result(
            &format!("commit.p{percent}.time"),
            millis(percentile(&times, percent)),
            "ms",
            &conditions,
        );
    }
    result(
        "commit.mean.time",
        millis(total.elapsed.div_f64(commit_count as f64)),
        "ms",
        &conditions,
    );
    result("commit.objects_read", total.objects_read(), "count", "exact: equals the tree diffs");

    // Nothing to do: the commit is in the store.
    let (elapsed, _) = best(20, |_| ingester.ingest_commit(&tip).unwrap());
    result(
        "commit.present.time",
        millis(elapsed),
        "ms",
        &format!("a commit the store holds, min of 20, {host}"),
    );

    // The same commits as a range, in batches of 1 and of 64.
    for batch in [1, 64] {
        let store = new_store();
        let options = IngestOptions { commits_per_batch: batch, ..options(threads) };
        let mut ingester = Ingester::new(&source, &store, options);
        ingester.ingest_commit(&base).unwrap();
        let stats = ingester.ingest_range(Some(&base), &tip).unwrap();
        assert_eq!(stats.objects_read(), total.objects_read());
        let conditions = format!(
            "{commit_count} commits as one first-parent range in batches of {batch}, \
             {} objects read, {threads} thread(s) allowed, 1 run, {host}",
            stats.objects_read()
        );
        result(&format!("range.batch{batch}.time"), millis(stats.elapsed), "ms", &conditions);
        result(
            &format!("range.batch{batch}.commits_per_s"),
            rate(stats.commits, stats.elapsed),
            "commits/s",
            &conditions,
        );
    }
    // Control: stock git lists the objects the same commits added.
    let (elapsed, lines) = best(3, |_| {
        let range = format!("{base}..{tip}");
        repo.git(&["rev-list", "--objects", "--no-object-names", "--first-parent", &range], b"")
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
    });
    result(
        "control.git_rev_list_objects.time",
        millis(elapsed),
        "ms",
        &format!(
            "git rev-list --objects --first-parent over the same range, {lines} lines, lists ids only, min of 3, {host}"
        ),
    );
}
