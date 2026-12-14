//! Micro-benchmarks for the functions on the hot paths: FUSE lookups, the
//! index writer's per-entry work and manifest reads.
//!
//! They are ignored tests so that they need no benchmark framework and can
//! be collected on any machine:
//!
//! ```sh
//! cargo test -p hr-core --release --test bench -- --ignored --nocapture
//! ```
//!
//! Each prints `RESULT <metric> <value> <unit> <conditions>` lines. A
//! microbenchmark supports design; it does not prove a budget
//! (R-PERF-REAL-WORKLOAD). The crate README has the figures of one run,
//! with the machine and the command; this file claims none.

// Benchmark helpers outside `#[test]` functions may unwrap too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::hint::black_box;
use std::time::Instant;

use hr_core::{
    ContentId, FileType, IndexStat, LfsPointer, Mode, Oid, Owner, PathHash, Sha256, StatFields,
    TreeEntryRef, clean_mtime, dir_ino, file_ino, path, tree_order_cmp,
};

const ROUNDS: usize = 7;

/// A small deterministic generator, so every run measures the same inputs.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn oid(&mut self) -> Oid {
        let mut bytes = [0u8; 20];
        for chunk in bytes.chunks_mut(8) {
            let word = self.next().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
        Oid::from_bytes(bytes)
    }
}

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

/// Runs `body` over `items` for several rounds and prints the best time
/// per item in nanoseconds.
fn bench<T>(metric: &str, detail: &str, items: &[T], mut body: impl FnMut(&T) -> u64) {
    let mut best = f64::INFINITY;
    let mut checksum = 0u64;
    for _ in 0..ROUNDS {
        let start = Instant::now();
        for item in items {
            checksum = checksum.wrapping_add(body(black_box(item)));
        }
        let elapsed = start.elapsed().as_secs_f64();
        best = best.min(elapsed * 1e9 / items.len() as f64);
    }
    black_box(checksum);
    println!(
        "RESULT hr_core.{metric} {best:.2} ns/op {}",
        conditions(ROUNDS, &format!("n={}; {detail}", items.len()))
    );
}

fn oids(n: usize) -> Vec<Oid> {
    let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
    (0..n).map(|_| rng.oid()).collect()
}

/// Paths shaped like source files: five components, eight to twelve bytes each.
fn paths(n: usize) -> Vec<Vec<u8>> {
    let mut rng = XorShift(0x1234_5678_9abc_def1);
    (0..n)
        .map(|_| {
            let mut out = Vec::new();
            for _ in 0..5 {
                let word = format!("{:x}", rng.next() | (1 << 31));
                path::push(&mut out, &word.as_bytes()[..8 + (word.len() % 5).min(word.len() - 8)]);
            }
            out
        })
        .collect()
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn bench_ids() {
    let ids = oids(100_000);
    bench("oid.to_hex", "20 bytes to 40 hex digits, no allocation", &ids, |oid| {
        u64::from(oid.to_hex()[0])
    });
    let hex: Vec<[u8; 40]> = ids.iter().map(Oid::to_hex).collect();
    bench("oid.from_hex", "40 hex digits to 20 bytes", &hex, |hex| {
        u64::from(Oid::from_hex(hex).unwrap().as_bytes()[0])
    });
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn bench_orders_and_paths() {
    let all = paths(100_000);
    // Names that share a prefix, the case where tree order does extra work.
    let names: Vec<(Vec<u8>, Vec<u8>)> = all
        .iter()
        .take(100_000)
        .map(|p| {
            let name = path::split_parent(p).1.to_vec();
            let mut longer = name.clone();
            longer.extend_from_slice(b".rs");
            (name, longer)
        })
        .collect();
    bench(
        "order.tree_cmp",
        "name against name plus suffix, tree against file",
        &names,
        |(a, b)| tree_order_cmp(a, Mode::Tree, b, Mode::Regular) as u64,
    );

    bench("path.validate_path", "5 components, about 50 bytes", &all, |p| {
        u64::from(path::validate_path(p).is_ok())
    });
    bench("path.components", "iterate 5 components", &all, |p| path::components(p).count() as u64);
    bench("path.split_parent", "about 50 bytes", &all, |p| path::split_parent(p).1.len() as u64);
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn bench_stat_contract() {
    let ids = oids(100_000);
    let owner = Owner { uid: 1000, gid: 1000 };
    let dir = PathHash::of_path(b"apps/web/src/components");

    bench(
        "ino.path_hash_child",
        "one BLAKE3 call: 16-byte parent hash plus a 12-byte name",
        &ids,
        |oid| {
            u64::from(
                PathHash::from_bytes(oid.as_bytes()[..16].try_into().unwrap())
                    .child(b"some_file.rs")
                    .as_bytes()[0],
            )
        },
    );
    let all = paths(100_000);
    bench("ino.path_hash_of_path", "5 components, about 50 bytes, 5 BLAKE3 calls", &all, |p| {
        u64::from(PathHash::of_path(p).as_bytes()[0])
    });
    bench(
        "ino.file_ino",
        "one XXH3 call over 50 bytes: view, path hash, blob oid, type",
        &ids,
        |oid| file_ino(owner, &dir, &ContentId::Blob(*oid), FileType::Regular),
    );
    bench("ino.dir_ino", "one XXH3 call over 49 bytes: view, commit oid, path hash", &ids, |oid| {
        dir_ino(owner, oid, &dir)
    });
    bench("stat.clean_mtime", "oid to mtime", &ids, |oid| clean_mtime(oid).unsigned_abs());

    let entries: Vec<TreeEntryRef<'static>> = ids
        .iter()
        .map(|oid| TreeEntryRef::from_validated(b"some_file.rs", Mode::Regular, *oid, 4096, None))
        .collect();
    bench(
        "stat.for_entry",
        "lstat fields of a file entry whose inode number is known, as the mount answers getattr",
        &entries,
        |e| StatFields::for_entry(e, 1 << 60, owner).unwrap().size,
    );
    bench(
        "stat.lookup",
        "first lookup of a file as the mount computes it: key (1 BLAKE3), natural number (1 XXH3), lstat fields",
        &entries,
        |e| {
            let ino = e.ino_key(owner, &ids[0], &dir).natural_ino();
            StatFields::for_entry(e, ino, owner).unwrap().ino
        },
    );
    bench(
        "stat.index_stat",
        "index stat data of a file entry, as the index writer computes it: 1 BLAKE3 call, 1 XXH3 call",
        &entries,
        |e| u64::from(IndexStat::for_entry(e, &dir, owner).unwrap().ino),
    );
    bench("entry.new", "validated construction, 12-byte name", &ids, |oid| {
        TreeEntryRef::new(b"some_file.rs", Mode::Regular, *oid, 4096, None).unwrap().size()
    });
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn bench_lfs_pointer() {
    let mut rng = XorShift(0xfeed_face_cafe_beef);
    let pointers: Vec<Vec<u8>> = (0..50_000)
        .map(|_| {
            let mut sha = [0u8; 32];
            for chunk in sha.chunks_mut(8) {
                chunk.copy_from_slice(&rng.next().to_le_bytes());
            }
            LfsPointer { sha256: Sha256::from_bytes(sha), size: rng.next() >> 24 }.encode()
        })
        .collect();
    bench("lfs.parse.pointer", "canonical pointer, about 135 bytes", &pointers, |p| {
        LfsPointer::parse(p).unwrap().size
    });
    let blobs: Vec<Vec<u8>> =
        (0..50_000).map(|i| format!("fn main() {{ println!(\"{i}\"); }}\n").into_bytes()).collect();
    bench(
        "lfs.parse.not_a_pointer",
        "ordinary small blob, rejected at the first line",
        &blobs,
        |b| u64::from(LfsPointer::parse(b).is_err()),
    );
    bench("lfs.recognize.pointer", "canonical pointer, as git-lfs decodes it", &pointers, |p| {
        LfsPointer::recognize(p).unwrap().unwrap().size
    });
}
