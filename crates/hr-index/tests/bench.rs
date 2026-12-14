//! Micro-benchmarks for the index writer and reader.
//!
//! They are ignored tests so that they need no benchmark framework and can
//! be collected on any machine:
//!
//! ```sh
//! cargo test -p hr-index --release --test bench -- --ignored --nocapture --test-threads 1
//! ```
//!
//! Each prints `RESULT <metric> <value> <unit> <conditions>` lines. The
//! tree is synthetic and shaped like the monorepo: 100,000 files in 13,010
//! directories, paths of about 55 bytes. The control arm
//! (R-PERF-ALWAYS-A-CONTROL-ARM) is stock `git read-tree` of the same
//! commit, whose output the native bytes are compared with in the same
//! run. A microbenchmark supports design; it does not prove a budget
//! (R-PERF-REAL-WORKLOAD).
//!
//! Two more measure single parts: `name_rules_100k`, what the name rules
//! cost the writer for the names of that tree, and `read_growing_paths`,
//! what long paths in a small version 4 file cost each part of the reader.

// Benchmark helpers outside `#[test]` functions may unwrap too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::hint::black_box;
use std::time::Instant;

use hr_core::{IndexStat, Mode, Oid, Owner, PathHash, TreeEntryRef};
use hr_index::{Index, IndexWriter, Tail, Trailer, WriteVersion, ZERO_STAT};

use common::{Repo, TreeItem, assert_same_bytes};

const ROUNDS: usize = 15;

/// The one-minute load average, because a wall-clock number taken on a
/// busy machine must say so (R-PERF-QUIET-MACHINE-FOR-TIME).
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

fn conditions(rounds: usize, detail: &str) -> String {
    let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
    format!(
        "os={} arch={} profile={profile} load1={} 1 thread, min of {rounds} rounds; {detail}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        load_average()
    )
}

fn result(metric: &str, value: f64, unit: &str, rounds: usize, detail: &str) {
    println!("RESULT hr_index.{metric} {value:.3} {unit} {}", conditions(rounds, detail));
}

/// The best wall-clock time of `rounds` runs of `body`, in milliseconds.
fn best_ms(rounds: usize, mut body: impl FnMut()) -> f64 {
    let mut best = f64::INFINITY;
    for _ in 0..rounds {
        let start = Instant::now();
        body();
        best = best.min(start.elapsed().as_secs_f64() * 1e3);
    }
    best
}

/// One step of a depth-first walk, as a store would report it.
enum Step {
    Enter(Vec<u8>, Oid),
    Leave,
    File(Vec<u8>, Mode, Oid),
}

/// File paths of the synthetic tree: `areas` top-level directories of 25
/// packages of 50 features of 8 files each (10,000 files per area).
fn synthetic_paths(areas: u32) -> Vec<Vec<u8>> {
    let mut paths = Vec::new();
    for area in 0..areas {
        for package in 0..25 {
            for feature in 0..50 {
                for file in 0..8 {
                    paths.push(
                        format!(
                            "area-{area:03}/package-{package:03}/src/feature-{feature:02}/component-{file}.tsx"
                        )
                        .into_bytes(),
                    );
                }
            }
        }
    }
    paths
}

/// A fake object id for the `n`-th object.
fn fake_oid(n: u64) -> Oid {
    let mut bytes = [0x5a; 20];
    bytes[..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
    Oid::from_bytes(bytes)
}

/// The walk for sorted file paths, with made-up object ids.
fn steps_from_paths(paths: &[Vec<u8>]) -> Vec<Step> {
    let mut steps = Vec::new();
    let mut open: Vec<&[u8]> = Vec::new();
    let mut next = 0;
    let mut oid = || {
        next += 1;
        fake_oid(next)
    };
    for path in paths {
        let (dir, name) = hr_core::path::split_parent(path);
        let wanted: Vec<&[u8]> = hr_core::path::components(dir).collect();
        let shared = open.iter().zip(&wanted).take_while(|(a, b)| a == b).count();
        for _ in shared..open.len() {
            steps.push(Step::Leave);
        }
        open.truncate(shared);
        for component in &wanted[shared..] {
            steps.push(Step::Enter(component.to_vec(), oid()));
            open.push(component);
        }
        steps.push(Step::File(name.to_vec(), Mode::Regular, oid()));
    }
    steps.extend(open.iter().map(|_| Step::Leave));
    steps
}

/// The walk for a listing made by `git ls-tree -r -t`.
fn steps_from_listing(items: &[TreeItem]) -> Vec<Step> {
    let mut steps = Vec::new();
    let mut open: Vec<&[u8]> = Vec::new();
    for item in items {
        while open.last().is_some_and(|dir| hr_core::path::strip_dir(&item.path, dir).is_none()) {
            steps.push(Step::Leave);
            open.pop();
        }
        let name = hr_core::path::split_parent(&item.path).1.to_vec();
        if item.mode == Mode::Tree {
            steps.push(Step::Enter(name, item.oid));
            open.push(&item.path);
        } else {
            steps.push(Step::File(name, item.mode, item.oid));
        }
    }
    steps.extend(open.iter().map(|_| Step::Leave));
    steps
}

/// Writes the walk with zero stat data.
fn write<'w>(writer: &'w mut IndexWriter, root: &Oid, steps: &[Step], tail: &Tail<'_>) -> &'w [u8] {
    let mut session = writer.begin(WriteVersion::V4, root);
    for step in steps {
        match step {
            Step::Enter(name, oid) => session.enter_tree(name, oid).unwrap(),
            Step::Leave => session.leave_tree().unwrap(),
            Step::File(name, mode, oid) => session.entry(name, *mode, oid, &ZERO_STAT).unwrap(),
        }
    }
    session.finish(tail).unwrap()
}

/// Writes the walk with the stat data of the stat contract, computed per
/// entry as a worktree creation without a template would.
fn write_with_contract<'w>(
    writer: &'w mut IndexWriter,
    root: &Oid,
    steps: &[Step],
    tail: &Tail<'_>,
) -> &'w [u8] {
    let owner = Owner { uid: 1000, gid: 1000 };
    let mut hashes = vec![PathHash::ROOT];
    let mut session = writer.begin(WriteVersion::V4, root);
    for step in steps {
        match step {
            Step::Enter(name, oid) => {
                session.enter_tree(name, oid).unwrap();
                hashes.push(hashes[hashes.len() - 1].child(name));
            }
            Step::Leave => {
                session.leave_tree().unwrap();
                hashes.pop();
            }
            Step::File(name, mode, oid) => {
                let entry = TreeEntryRef::from_validated(name, *mode, *oid, 1234, None);
                let stat = IndexStat::for_entry(&entry, &hashes[hashes.len() - 1], owner).unwrap();
                session.entry(name, *mode, oid, &stat).unwrap();
            }
        }
    }
    session.finish(tail).unwrap()
}

const TOKEN: &[u8] = b"hr1:0123456789abcdef:0:0";

fn product_tail() -> Tail<'static> {
    Tail { fsmonitor_token: Some(TOKEN), ..Tail::plain(Trailer::Zero) }
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture"]
fn write_100k_against_git_read_tree() {
    let paths = synthetic_paths(10);
    assert_eq!(paths.len(), 100_000);
    let repo = Repo::init("bench");
    let blob = repo.blob(b"export const component = 1;\n");
    let files: Vec<(Mode, Oid, Vec<u8>)> =
        paths.into_iter().map(|path| (Mode::Regular, blob, path)).collect();
    let commit = repo.commit(&files);
    let items = repo.ls_tree(&commit);
    let root = repo.root_tree(&commit);
    let steps = steps_from_listing(&items);
    let directories = items.iter().filter(|item| item.mode == Mode::Tree).count();
    let shape = format!("100,000 entries, {directories} directories, synthetic tree");

    let mut writer = IndexWriter::new();
    for (name, settings, trailer) in [
        ("v4_skiphash", ["index.version=4", "index.skipHash=true"], Trailer::Zero),
        ("v4_sha1", ["index.version=4", "index.skipHash=false"], Trailer::Sha1),
    ] {
        let tail = Tail::plain(trailer);
        // Verified in the same run: the bytes timed are git's bytes.
        let git = repo.read_tree(&commit, &settings);
        let native = write(&mut writer, &root, &steps, &tail).to_vec();
        assert_same_bytes(&native, &git, name);

        let native_ms = best_ms(ROUNDS, || {
            black_box(write(&mut writer, &root, black_box(&steps), &tail).len());
        });
        let git_ms = best_ms(5, || {
            black_box(repo.read_tree(&commit, &settings).len());
        });
        let detail = format!("{shape}, {} bytes, zero stat, cache-tree, in memory", native.len());
        result(&format!("write.{name}.100k"), native_ms, "ms", ROUNDS, &detail);
        result(
            &format!("control.git_read_tree.{name}.100k"),
            git_ms,
            "ms",
            5,
            &format!("{shape}; stock git process, index written to a file and read back"),
        );
        result(
            &format!("write.{name}.100k.ratio_to_git"),
            native_ms / git_ms,
            "ratio",
            ROUNDS,
            "native time divided by the git read-tree time of the same run",
        );
    }

    // What a worktree creation writes: version 4, no hash, fsmonitor
    // token, and stat data from the stat contract.
    let tail = product_tail();
    let ms = best_ms(ROUNDS, || {
        black_box(write(&mut writer, &root, black_box(&steps), &tail).len());
    });
    result("write.v4_skiphash_fsmn.100k", ms, "ms", ROUNDS, &format!("{shape}, zero stat"));
    let ms = best_ms(ROUNDS, || {
        black_box(write_with_contract(&mut writer, &root, black_box(&steps), &tail).len());
    });
    result(
        "write.v4_skiphash_fsmn_contract_stat.100k",
        ms,
        "ms",
        ROUNDS,
        &format!(
            "{shape}, stat words from hr_core::IndexStat::for_entry (1 BLAKE3 and 1 XXH3 per entry)"
        ),
    );
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture"]
fn write_scales_linearly() {
    let mut writer = IndexWriter::new();
    let root = fake_oid(0);
    let tail = product_tail();
    let mut per_entry = Vec::new();
    for (label, areas) in [("10k", 1), ("100k", 10), ("1m", 100)] {
        let paths = synthetic_paths(areas);
        let steps = steps_from_paths(&paths);
        let rounds = if areas == 100 { 5 } else { ROUNDS };
        let mut bytes = 0;
        let ms = best_ms(rounds, || {
            bytes = write(&mut writer, &root, black_box(&steps), &tail).len();
        });
        let detail = format!("{} entries, {bytes} bytes, zero stat, synthetic tree", paths.len());
        result(&format!("write.v4_skiphash_fsmn.{label}"), ms, "ms", rounds, &detail);
        #[allow(clippy::cast_precision_loss)]
        let ns = ms * 1e6 / paths.len() as f64;
        result(
            &format!("write.v4_skiphash_fsmn.{label}.per_entry"),
            ns,
            "ns/entry",
            rounds,
            &detail,
        );
        per_entry.push(ns);
    }
    // Not a threshold on time, only on shape: ten times the entries must
    // not cost much more per entry.
    assert!(per_entry[2] < per_entry[1] * 3.0, "{per_entry:?}");
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture"]
fn read_100k() {
    let paths = synthetic_paths(10);
    let steps = steps_from_paths(&paths);
    let root = fake_oid(0);
    let mut writer = IndexWriter::new();
    let detail = "100,000 entries, synthetic tree, cache-tree and fsmonitor extension";

    for (name, trailer) in [("v4_skiphash", Trailer::Zero), ("v4_sha1", Trailer::Sha1)] {
        let tail = Tail { trailer, ..product_tail() };
        let bytes = write(&mut writer, &root, &steps, &tail).to_vec();
        let ms = best_ms(ROUNDS, || {
            black_box(Index::parse(black_box(&bytes)).unwrap().entry_count());
        });
        result(
            &format!("parse.{name}.100k"),
            ms,
            "ms",
            ROUNDS,
            &format!("{detail}; full validation"),
        );
    }

    let bytes = write(&mut writer, &root, &steps, &product_tail()).to_vec();
    let index = Index::parse(&bytes).unwrap();
    let ms = best_ms(ROUNDS, || {
        let mut entries = index.entries();
        let mut total = 0usize;
        while let Some(entry) = entries.next() {
            total += entry.path.len();
        }
        black_box(total);
    });
    result("entries.v4.100k", ms, "ms", ROUNDS, &format!("{detail}; walk of a parsed index"));
    let ms = best_ms(ROUNDS, || index.check_cache_tree().unwrap());
    result("check_cache_tree.100k", ms, "ms", ROUNDS, detail);
}

/// What the writer pays for the name rules of stock git: one call of
/// `hr_core::path::judge` for every directory it enters and every entry it
/// writes. Timed alone, on the names of the synthetic tree.
#[test]
#[ignore = "benchmark: run with --ignored --nocapture"]
fn name_rules_100k() {
    let steps = steps_from_paths(&synthetic_paths(10));
    let names: Vec<(&[u8], bool)> = steps
        .iter()
        .filter_map(|step| match step {
            Step::Enter(name, _) => Some((name.as_slice(), false)),
            Step::File(name, _, _) => Some((name.as_slice(), true)),
            Step::Leave => None,
        })
        .collect();
    assert_eq!(names.len(), 113_010);
    let rounds = 40;
    let ms = best_ms(rounds, || {
        let mut refused = 0usize;
        for &(name, last) in &names {
            let refusal = hr_core::path::judge(black_box(name), last);
            refused += usize::from(refusal.every_entry) + usize::from(refusal.symlinks);
        }
        assert_eq!(black_box(refused), 0);
    });
    let detail = "hr_core::path::judge on 100,000 file names and 13,010 directory names";
    result("name_rules.100k", ms, "ms", rounds, detail);
    #[allow(clippy::cast_precision_loss)]
    let ns = ms * 1e6 / names.len() as f64;
    result("name_rules.100k.per_name", ns, "ns/name", rounds, detail);
}

/// A version 4 index whose every path is one byte longer than the path
/// before it, all in the root, with a cache-tree: 65 bytes of file for
/// each entry, and paths that add up to the square of the entry count.
fn growing_paths_index(entries: usize) -> Vec<u8> {
    let mut bytes = b"DIRC\0\0\0\x04".to_vec();
    bytes.extend_from_slice(&u32::try_from(entries).unwrap().to_be_bytes());
    for at in 0..entries {
        let mut fixed = [0u8; 62];
        fixed[24..28].copy_from_slice(&0o100_644u32.to_be_bytes());
        fixed[40..60].copy_from_slice(fake_oid(1).as_bytes());
        let bits = u16::try_from((at + 1).min(0xfff)).unwrap();
        fixed[60..62].copy_from_slice(&bits.to_be_bytes());
        bytes.extend_from_slice(&fixed);
        // Cut nothing from the path before, add one byte, NUL.
        bytes.extend_from_slice(&[0, b'a', 0]);
    }
    let mut tree = format!("\0{entries} 0\n").into_bytes();
    tree.extend_from_slice(fake_oid(0).as_bytes());
    bytes.extend_from_slice(b"TREE");
    bytes.extend_from_slice(&u32::try_from(tree.len()).unwrap().to_be_bytes());
    bytes.extend_from_slice(&tree);
    bytes.extend_from_slice(&[0; 20]);
    bytes
}

/// What pays for the length of the paths, and what does not: the parse
/// and the cursor take time in proportion to the file; a caller that
/// reads every path, and `check_cache_tree`, take time in proportion to
/// the paths. One round each: the last two take seconds.
#[test]
#[ignore = "benchmark: run with --ignored --nocapture"]
fn read_growing_paths() {
    for (label, entries) in [("100k", 100_000usize), ("200k", 200_000)] {
        let bytes = growing_paths_index(entries);
        #[allow(clippy::cast_precision_loss)]
        let path_bytes = (entries * (entries + 1) / 2) as f64;
        let detail = format!(
            "{entries} entries, each path one byte longer than the one before, {} bytes of file, {:.1} GB of paths",
            bytes.len(),
            path_bytes / 1e9
        );
        let ms = best_ms(1, || {
            black_box(Index::parse(black_box(&bytes)).unwrap().entry_count());
        });
        result(&format!("growing_paths.{label}.parse"), ms, "ms", 1, &detail);

        let index = Index::parse(&bytes).unwrap();
        let ms = best_ms(1, || {
            let mut cursor = index.entries();
            let mut stages = 0usize;
            while let Some(entry) = cursor.next() {
                stages += usize::from(entry.flags.stage);
            }
            black_box(stages);
        });
        result(
            &format!("growing_paths.{label}.cursor_without_the_paths"),
            ms,
            "ms",
            1,
            &format!("{detail}; walk of a parsed index that reads no path"),
        );
        let ms = best_ms(1, || {
            let mut cursor = index.entries();
            let mut sum = 0u64;
            while let Some(entry) = cursor.next() {
                sum += entry.path.iter().map(|&byte| u64::from(byte)).sum::<u64>();
            }
            black_box(sum);
        });
        result(
            &format!("growing_paths.{label}.cursor_reading_every_path"),
            ms,
            "ms",
            1,
            &format!("{detail}; walk of a parsed index that reads every byte of every path"),
        );
        let ms = best_ms(1, || index.check_cache_tree().unwrap());
        result(&format!("growing_paths.{label}.check_cache_tree"), ms, "ms", 1, &detail);
    }
}
