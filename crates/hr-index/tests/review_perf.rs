//! Review evidence, performance and API lens (2026-11-19).
//!
//! Written by an independent reviewer, not part of the crate's own suite.
//! Every test is ignored so that the default gate stays as the builders
//! left it. Run with:
//!
//! ```sh
//! cargo test -p hr-index --release --test review_perf -- --ignored --nocapture --test-threads=1
//! ```

// Benchmark helpers outside `#[test]` functions may unwrap too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// A counting allocator cannot be written without unsafe. The blocks below
// only forward to the system allocator.
#![allow(unsafe_code)]
#![allow(clippy::cast_precision_loss)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::time::Instant;

use hr_core::{IndexStat, Mode, Oid, Owner, PathHash, TreeEntryRef};
use hr_index::{Index, IndexWriter, Tail, Trailer, WriteVersion, ZERO_STAT};

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: every call is forwarded unchanged to the system allocator; the
// counter is a thread-local cell without a destructor, so touching it
// inside the allocator cannot recurse.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        // SAFETY: the caller's contract is passed on as it is.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract is passed on as it is.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        // SAFETY: the caller's contract is passed on as it is.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn load_average() -> String {
    std::process::Command::new("sysctl")
        .args(["-n", "vm.loadavg"])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| text.split_whitespace().nth(1).map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

fn result(metric: &str, value: f64, unit: &str, what: &str) {
    println!(
        "RESULT review.index.{metric} {value:.3} {unit} {what}; {} {}, release={}, 1 thread, load {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        !cfg!(debug_assertions),
        load_average()
    );
}

fn best_ms(rounds: usize, mut body: impl FnMut()) -> f64 {
    (0..rounds)
        .map(|_| {
            let start = Instant::now();
            body();
            start.elapsed().as_secs_f64() * 1e3
        })
        .fold(f64::INFINITY, f64::min)
}

fn fake_oid(n: u64) -> Oid {
    let mut bytes = [0u8; 20];
    bytes[..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes());
    bytes[12..].copy_from_slice(&n.to_be_bytes());
    Oid::from_bytes(bytes)
}

/// The names of a tree shaped like the monorepo: `areas` top directories,
/// each with 10 packages of 10 directories of 8 files (800 files per
/// area). Built once, so that a timed walk allocates nothing itself.
struct Names {
    areas: Vec<Vec<u8>>,
    packages: Vec<Vec<u8>>,
    dirs: Vec<Vec<u8>>,
    files: Vec<Vec<u8>>,
}

impl Names {
    fn new(areas: u32) -> Names {
        let digit = |n: u32| b'0' + u8::try_from(n).unwrap();
        Names {
            areas: (0..areas).map(|i| format!("area{i:04}").into_bytes()).collect(),
            packages: (0..10).map(|i| [&b"package-"[..], &[digit(i)]].concat()).collect(),
            dirs: (0..10).map(|i| [&b"src"[..], &[digit(i)]].concat()).collect(),
            files: (0..8)
                .map(|i| [&b"component-file-"[..], &[digit(i)], b".tsx"].concat())
                .collect(),
        }
    }

    fn entries(&self) -> usize {
        self.areas.len() * self.packages.len() * self.dirs.len() * self.files.len()
    }
}

/// Writes the index of the tree `names` describes and returns its bytes.
fn walk<'w>(
    writer: &'w mut IndexWriter,
    names: &Names,
    contract: bool,
    tail: &Tail<'_>,
) -> &'w [u8] {
    let owner = Owner { uid: 1000, gid: 1000 };
    let mut session = writer.begin(WriteVersion::V4, &fake_oid(0));
    let mut n = 1u64;
    for area in &names.areas {
        session.enter_tree(area, &fake_oid(n)).unwrap();
        let area_hash = PathHash::ROOT.child(area);
        for package in &names.packages {
            session.enter_tree(package, &fake_oid(n + 1)).unwrap();
            let package_hash = area_hash.child(package);
            for dir in &names.dirs {
                session.enter_tree(dir, &fake_oid(n + 2)).unwrap();
                let dir_hash = package_hash.child(dir);
                for file in &names.files {
                    n += 3;
                    let oid = fake_oid(n);
                    let stat = if contract {
                        let entry =
                            TreeEntryRef::from_validated(file, Mode::Regular, oid, n % 9000, None);
                        IndexStat::for_entry(&entry, &dir_hash, owner).unwrap()
                    } else {
                        ZERO_STAT
                    };
                    session.entry(file, Mode::Regular, &oid, &stat).unwrap();
                }
                session.leave_tree().unwrap();
            }
            session.leave_tree().unwrap();
        }
        session.leave_tree().unwrap();
    }
    session.finish(tail).unwrap()
}

const TOKEN: &[u8] = b"hr:0123456789abcdef:0000000000000001";

fn product_tail() -> Tail<'static> {
    Tail { fsmonitor_token: Some(TOKEN), ..Tail::plain(Trailer::Zero) }
}

/// The writer's promise: a reused writer allocates nothing once its
/// buffers have grown. Counted exactly.
#[test]
#[ignore = "review demonstration: run explicitly with --ignored --nocapture"]
fn review_writer_reuse_allocates_nothing() {
    let names = Names::new(125);
    let tail = product_tail();
    let mut writer = IndexWriter::new();
    let _ = walk(&mut writer, &names, false, &tail);
    let before = ALLOCATIONS.get();
    let len = walk(&mut writer, &names, true, &tail).len();
    let allocations = ALLOCATIONS.get() - before;
    println!(
        "RESULT review.index.alloc.second_write {allocations} allocations for {} entries ({len} bytes), stat contract included",
        names.entries()
    );
    assert_eq!(allocations, 0, "a reused writer allocated");
}

/// Index write at 100,000 and 1,000,000 entries, with zero stat words and
/// with the stat contract computed per entry, and what a full parse costs
/// (the only way the public API offers to find the fsmonitor token or an
/// extension inside a written index).
#[test]
#[ignore = "review benchmark: run explicitly with --ignored --nocapture"]
fn review_write_and_parse_at_scale() {
    let tail = product_tail();
    let mut writer = IndexWriter::new();
    for (label, areas, rounds) in [("100k", 125u32, 15usize), ("1m", 1250, 5)] {
        let names = Names::new(areas);
        let entries = names.entries() as f64;
        let len = walk(&mut writer, &names, false, &tail).len();
        let zero = best_ms(rounds, || {
            black_box(walk(&mut writer, &names, false, &tail).len());
        });
        let contract = best_ms(rounds, || {
            black_box(walk(&mut writer, &names, true, &tail).len());
        });
        let what = format!(
            "{entries} entries, {len} bytes, v4, skipHash, cache-tree, FSMN; min of {rounds}"
        );
        result(&format!("write.zero_stat.{label}"), zero, "ms", &what);
        result(&format!("write.contract_stat.{label}"), contract, "ms", &what);
        result(
            &format!("write.contract_stat.{label}.per_entry"),
            contract * 1e6 / entries,
            "ns/entry",
            &format!(
                "{what}; zero stat is {:.1} ns/entry, ratio {:.1}x",
                zero * 1e6 / entries,
                contract / zero
            ),
        );
        result(&format!("bytes_per_entry.{label}"), len as f64 / entries, "bytes/entry", &what);

        // To learn where the token is (a template records that offset so
        // that delivery can patch it), a caller parses the whole file once,
        // at bake time, and subtracts pointers.
        let bytes = walk(&mut writer, &names, false, &tail).to_vec();
        let mut offset = 0usize;
        let parse = best_ms(rounds, || {
            let index = Index::parse(&bytes).unwrap();
            let token = index.fsmonitor().unwrap().token;
            offset = token.as_ptr() as usize - bytes.as_ptr() as usize;
            black_box(offset);
        });
        assert_eq!(&bytes[offset..offset + TOKEN.len()], TOKEN);
        result(
            &format!("find_token_offset_by_full_parse.{label}"),
            parse,
            "ms",
            &format!("{what}; Index::parse + pointer subtraction, the route a bake takes"),
        );
    }
}
