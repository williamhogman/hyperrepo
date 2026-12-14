//! The workloads with the real tools, on the Linux test VM
//! (R-TEST-ON-THE-REAL-PLATFORM): ripgrep, strace and the kernel's
//! memory accounting on the plain arm, as any user; the btrfs snapshot
//! arm on a loop-mounted volume, as root. Elsewhere each test prints
//! `SKIPPED` and returns.
//!
//! The data is the same small seeded repository as on the host: these
//! tests show that the harness measures correctly, not how fast the rig
//! is. The numbers of the monorepo come from
//! `scripts/vm-baseline.sh`.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

use hr_bench::BenchResult;
use hr_bench::measure::Tools;
use hr_bench::result::{Arm, Kind};
use hr_bench::workload::{self, Report, Rig, ids};
use hr_testkit::mounts::{MountGuard, MountTable};
use hr_testkit::privilege::{Privileges, skip_unless};
use support::Fixture;

fn on_path(program: &str) -> bool {
    Command::new(program).arg("--version").output().is_ok_and(|output| output.status.success())
}

fn run(rig: &Rig, id: &str) -> Report {
    let report =
        workload::by_id(id).unwrap().run(rig).unwrap_or_else(|error| panic!("{id}: {error}"));
    assert!(report.refused.is_empty(), "{id}: {:?}", report.refused);
    report
}

fn value(report: &Report, arm: Arm, metric: &str, condition: (&str, &str)) -> f64 {
    let matching: Vec<&BenchResult> = report
        .results
        .iter()
        .filter(|result| result.arm == arm && result.metric == metric)
        .filter(|result| {
            result.conditions.get(condition.0).is_some_and(|value| value == condition.1)
        })
        .collect();
    assert_eq!(matching.len(), 1, "{metric} {condition:?}: {:?}", report.results);
    matching[0].value
}

/// Directories of the tree at a commit, the root included.
fn directories(fixture: &Fixture, commit: &str) -> f64 {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(&fixture.source)
        .args(["ls-tree", "-r", "-d", "--name-only", commit])
        .output()
        .unwrap();
    assert!(output.status.success());
    let count = String::from_utf8_lossy(&output.stdout).lines().count() + 1;
    f64::from(u32::try_from(count).unwrap())
}

#[test]
fn the_real_tools_count_what_stock_git_does() {
    let found = Privileges::detect();
    let ready = found.linux && on_path("rg") && on_path("strace");
    if let Some(reason) = skip_unless(ready, "Linux with ripgrep and strace") {
        println!("{reason}");
        return;
    }
    let fixture = Fixture::new("vm-tools");
    let mut config = fixture.config();
    config.tools = Tools::default();
    // A second, smaller tree: one top-level directory of the first, as
    // a commit of its own in the test's repository.
    let source_git = |args: &[&str]| {
        let output =
            Command::new("git").arg("--git-dir").arg(&fixture.source).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    let subtree = source_git(&["rev-parse", &format!("{}:apps", fixture.head)]);
    let small = source_git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit-tree",
        &subtree,
        "-m",
        "one directory",
    ]);
    let small_entries = source_git(&["ls-tree", "-r", "--name-only", &small]).lines().count();
    assert!(small_entries > 0 && (small_entries as u64) < fixture.tracked);
    config.params.size_commits =
        vec![("small".into(), small.clone()), ("head".into(), fixture.head.clone())];
    let rig = Rig::open(config).unwrap();
    #[allow(clippy::cast_precision_loss)]
    let tracked = fixture.tracked as f64;

    // Status on a plain checkout: one lstat per tracked file from
    // trace2, and one opendir per directory of the tree from strace.
    let status = run(&rig, ids::STATUS_CLEAN);
    let settled = ("phase", "settled");
    assert_eq!(value(&status, Arm::PlainExt4, "git.status.lstat", settled), tracked);
    assert_eq!(value(&status, Arm::PlainExt4, "git.status.content_reads", settled), 0.0);
    assert_eq!(value(&status, Arm::PlainExt4, "git.status.index_writes", settled), 0.0);
    assert_eq!(
        value(&status, Arm::PlainExt4, "git.status.opendir", settled),
        directories(&fixture, &fixture.head)
    );
    // `status -uno` lists no directory at all.
    let forms = run(&rig, ids::STATUS_FORMS);
    assert_eq!(value(&forms, Arm::PlainExt4, "git.status.opendir", ("form", "uno")), 0.0);
    assert_eq!(value(&forms, Arm::PlainExt4, "git.status.lstat", ("form", "uno")), tracked);

    // A stock checkout makes system calls per file: the larger tree
    // costs at least one more file-system call for every file it has
    // more, and the spread says so.
    let syscalls = run(&rig, ids::CREATE_SYSCALLS);
    let at_head = value(&syscalls, Arm::PlainExt4, "create.syscalls.fs", ("size", "head"));
    let at_small = value(&syscalls, Arm::PlainExt4, "create.syscalls.fs", ("size", "small"));
    #[allow(clippy::cast_precision_loss)]
    let more_files = tracked - small_entries as f64;
    assert!(at_small > 0.0 && at_head >= at_small + more_files, "{at_small} {at_head}");
    assert_eq!(
        value(&syscalls, Arm::PlainExt4, "create.syscalls.spread", ("sizes", "2")),
        at_head - at_small
    );
    let all = value(&syscalls, Arm::PlainExt4, "create.syscalls", ("size", "head"));
    assert!(all > at_head, "{all} {at_head}");

    // A branch switch with no hook opens no directory of the worktree.
    let switch = run(&rig, ids::GIT_OPENDIR);
    assert_eq!(value(&switch, Arm::PlainExt4, "git.switch.opendir", ("subject", "plain")), 0.0);

    // ripgrep and find crawl; the kernel's page cache is readable.
    for id in
        [ids::RG_WARM, ids::FIND_WARM, ids::FIRST_CRAWL, ids::SECOND_WORKTREE, ids::FRESH_CRAWL]
    {
        let report = run(&rig, id);
        assert!(report.results.iter().any(|result| result.kind == Kind::WallClock), "{id}");
    }
    let cache = run(&rig, ids::PAGECACHE_SHARE);
    assert!(cache.results[0].conditions["tree_bytes"].parse::<u64>().unwrap() > 0);

    rig.close().unwrap();
    assert_eq!(support::leftovers(&fixture.control_dir()), Vec::<PathBuf>::new());
}

/// A btrfs volume on a loop device, mounted below `/tmp`, gone on drop.
struct BtrfsVolume {
    mount: PathBuf,
    device: String,
    _guard: MountGuard,
}

impl BtrfsVolume {
    fn new(dir: &Path) -> BtrfsVolume {
        let ok = |program: &str, args: &[&str]| {
            let output = Command::new(program).args(args).output().unwrap();
            assert!(
                output.status.success(),
                "{program} {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        let image = dir.join("btrfs.img");
        let mount = dir.join("btrfs");
        std::fs::create_dir_all(&mount).unwrap();
        ok("truncate", &["-s", "1G", &image.to_string_lossy()]);
        ok("mkfs.btrfs", &["-q", "-f", &image.to_string_lossy()]);
        let device = ok("losetup", &["--find", "--show", &image.to_string_lossy()]);
        let mut guard = MountGuard::new();
        guard.register(&mount);
        ok("mount", &["-o", "noatime", &device, &mount.to_string_lossy()]);
        BtrfsVolume { mount, device, _guard: guard }
    }
}

impl Drop for BtrfsVolume {
    fn drop(&mut self) {
        // The guard unmounts after this body: detach is deferred by the
        // kernel until then.
        let _ = Command::new("umount").arg(&self.mount).output();
        let _ = Command::new("losetup").args(["-d", &self.device]).output();
    }
}

#[test]
fn the_btrfs_arm_makes_clean_worktrees_and_removes_them() {
    let found = Privileges::detect();
    let ready = found.linux && found.root && on_path("mkfs.btrfs");
    if let Some(reason) = skip_unless(ready, "Linux, root and btrfs-progs") {
        println!("{reason}");
        return;
    }
    let before = MountTable::snapshot();
    let fixture = Fixture::new("vm-btrfs");
    // Mount points live below /tmp on the rig.
    let holder = PathBuf::from(format!("/tmp/hr-p8-bench-test-{}", std::process::id()));
    std::fs::create_dir_all(&holder).unwrap();
    {
        let volume = BtrfsVolume::new(&holder);
        let mut config = fixture.config();
        config.tools = Tools::default();
        config.btrfs_dir = Some(volume.mount.clone());
        let rig = Rig::open(config).unwrap();
        let labels: Vec<&str> = rig.subjects().map(hr_bench::subject::Subject::label).collect();
        assert_eq!(labels, ["plain", "btrfs"]);
        #[allow(clippy::cast_precision_loss)]
        let tracked = fixture.tracked as f64;

        // A snapshot worktree is clean for stock git at once, with no
        // content read and no index write: the base index is valid in it.
        let status = run(&rig, ids::STATUS_CLEAN);
        let first = ("phase", "first");
        assert_eq!(value(&status, Arm::BtrfsSnapshot, "git.status.lstat", first), tracked);
        assert_eq!(value(&status, Arm::BtrfsSnapshot, "git.status.content_reads", first), 0.0);
        assert_eq!(value(&status, Arm::BtrfsSnapshot, "git.status.index_writes", first), 0.0);

        // Readiness needs one status; creation is constant time, so
        // every level and the full sample count run, each with the
        // plain control from this run.
        let ready = run(&rig, ids::R0);
        assert_eq!(value(&ready, Arm::BtrfsSnapshot, "r0.status_runs", ("subject", "btrfs")), 1.0);
        let create = run(&rig, ids::CREATE_WARM);
        let levels: Vec<&BenchResult> = create
            .results
            .iter()
            .filter(|result| result.arm == Arm::BtrfsSnapshot && result.metric == "create.wall_ms")
            .collect();
        assert_eq!(levels.len(), 2);
        assert!(levels.iter().all(|result| result.control.is_some()));

        // A snapshot at another commit, a checkout across commits, a
        // dirty removal and a dense node all work with stock git.
        for id in [
            ids::CHECKOUT_DISTANCE,
            ids::STATUS_AGED,
            ids::REMOVE_FORCED,
            ids::DENSITY,
            ids::ATTACH_STATUS,
            ids::FRESH_CRAWL,
            ids::CREATE_SYSCALLS,
        ] {
            let report = run(&rig, id);
            assert!(report.results.iter().any(|result| result.arm == Arm::BtrfsSnapshot), "{id}");
        }

        rig.close().unwrap();
        // Every subvolume and the repository are gone.
        let left: Vec<_> = std::fs::read_dir(volume.mount.join("hr-bench-btrfs"))
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default();
        assert_eq!(left, Vec::<PathBuf>::new());
    }
    std::fs::remove_dir_all(&holder).unwrap();
    // The VM is shared: other tests mount and unmount while this one
    // runs. Only this test's own paths are its to answer for.
    let leaked: Vec<PathBuf> = before
        .leaked_since()
        .into_iter()
        .filter(|point| point.starts_with(&holder) || point.starts_with(fixture.tmp.path()))
        .collect();
    assert_eq!(leaked, Vec::<PathBuf>::new());
    assert_eq!(support::leftovers(&fixture.control_dir()), Vec::<PathBuf>::new());
}
