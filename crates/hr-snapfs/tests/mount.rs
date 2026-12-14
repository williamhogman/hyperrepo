//! The core behind a real mount: what the Linux kernel does with the
//! replies (R-TEST-ON-THE-REAL-PLATFORM, R-ENG-KERNEL-FACTS-ARE-VERIFIED).
//!
//! The fake kernel checks the bytes of every reply; it cannot show that
//! the kernel reads them as meant, caches what must be cached and asks
//! again for what must not be. These tests mount the fixture repository
//! through `hr_fuse::linux` with the c5 configuration and use it as any
//! process would: `lstat`, `readdir`, `read`, `readlink`, `find`, `rg`.
//!
//! They need Linux, root and `/dev/fuse`; elsewhere each prints `SKIPPED`
//! and returns. Lines that start with `KERNEL-FACT` or `RESULT` are the
//! record: run with `--nocapture`. Mount points are under
//! `/tmp/hr-p3-snapfs-core-*`, removed when a test ends.

#![cfg(target_os = "linux")]
// Helpers outside a test function unwrap too: a failed step of a test is
// a failed test.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{DirEntryExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hr_common::Counter;
use hr_core::{ContentId, Oid, Sha256, tree_order_cmp};
use hr_fuse::linux;
use hr_fuse::session::C5;
use hr_fuse::{Transport, TransportError};
use hr_snapfs::core::{Miss, MissOutcome, ParkedRead, serve};
use hr_store::{BlobEncoder, content_id_of};
use hr_testkit::mounts::{MountGuard, MountTable};
use hr_testkit::privilege::{Privileges, skip_unless};

use support::{Commit, Fixture};

/// The view these tests mount and read: of the fixture's owner on real
/// root, of the one owner there is in a user namespace of one identity.
static VIEW: std::sync::LazyLock<hr_common::View> = std::sync::LazyLock::new(support::mounted_view);

/// How long a test may take before its mount is aborted, so that a
/// request nobody answers fails the test instead of hanging it: the
/// reader of such a request cannot be interrupted, not even by a kill
/// [seen on Linux 7.0: `request_wait_answer` waits it out].
const DEADLINE: Duration = Duration::from_secs(120);

/// Abort the session behind a mount point and take the mount away: every
/// request in flight fails, and every reader returns.
fn force_unmount(mnt: &Path) {
    let _ = Command::new("umount").arg("-f").arg(mnt).output();
    let _ = Command::new("umount").arg("-l").arg(mnt).output();
}

/// The fixture, mounted.
struct Mounted {
    fx: Fixture,
    scratch: PathBuf,
    mnt: PathBuf,
    threads: Vec<JoinHandle<Result<(), TransportError>>>,
    before: MountTable,
    closed: Arc<AtomicBool>,
    _guard: MountGuard,
}

impl Mounted {
    /// Mount the fixture with `threads` request threads, or print why
    /// not and return `None`.
    fn open(name: &str, threads: u32) -> Option<Mounted> {
        let privileges = Privileges::detect();
        if let Some(reason) = skip_unless(privileges.privileged_tier(), "Linux, root and /dev/fuse")
        {
            println!("{reason}");
            return None;
        }
        let before = MountTable::snapshot();
        let scratch =
            PathBuf::from(format!("/tmp/hr-p3-snapfs-core-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        let mnt = scratch.join("mnt");
        fs::create_dir_all(&mnt).unwrap();
        let mut guard = MountGuard::new();
        guard.register(&mnt);
        let fx = Fixture::new(name, 1);
        // As the daemon does: only the owners this process's user
        // namespace maps are served.
        fx.fs.serve_owners(hr_common::IdMap::of_process().clone());
        let session = linux::open_session(&mnt, &C5::new(threads, 256, 192)).unwrap();
        println!(
            "KERNEL-FACT init minor={} max_read={} flags={:?}",
            session.negotiated.minor,
            session.negotiated.max_read,
            hr_fuse::abi::init_flags::names(session.negotiated.flags)
        );
        let threads = session
            .descriptors
            .into_iter()
            .map(|descriptor| {
                let fs = Arc::clone(&fx.fs);
                let transport: Arc<dyn Transport> = Arc::new(descriptor);
                std::thread::spawn(move || serve(&fs, &transport))
            })
            .collect();
        // The watchdog: a test that is not done at the deadline loses its
        // mount, and whatever it was blocked in fails.
        let closed = Arc::new(AtomicBool::new(false));
        {
            let (closed, mnt) = (Arc::clone(&closed), mnt.clone());
            std::thread::spawn(move || {
                let deadline = Instant::now() + DEADLINE;
                while !closed.load(Ordering::SeqCst) {
                    if Instant::now() >= deadline {
                        println!("the test is not done after {DEADLINE:?}: aborting its mount");
                        force_unmount(&mnt);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
        }
        Some(Mounted { fx, scratch, mnt, threads, before, closed, _guard: guard })
    }

    /// The directory of a commit in the fixture's view.
    fn root(&self, commit: &Commit) -> PathBuf {
        self.mnt.join(VIEW.to_string()).join(commit.id.to_string())
    }

    fn count(&self, counter: Counter) -> u64 {
        self.fx.count(counter)
    }

    fn roundtrips(&self) -> u64 {
        self.fx.counters.snapfs_roundtrips()
    }

    /// Unmount, end the request threads and check that nothing is left.
    fn close(mut self) {
        // The rig is shared: a process of another test that walks /tmp
        // holds the mount for a moment (seen once in 230 runs, cause not
        // caught). Whoever holds it is printed, and the unmount waits for
        // it within a bound; a mount that stays busy fails the test.
        let patience = Instant::now() + Duration::from_secs(5);
        while !linux::unmount(&self.mnt, false).unwrap() {
            let holders = Command::new("fuser").arg("-vm").arg(&self.mnt).output().unwrap();
            println!(
                "NOTE the mount is busy: {}{}",
                String::from_utf8_lossy(&holders.stdout),
                String::from_utf8_lossy(&holders.stderr)
            );
            assert!(Instant::now() < patience, "the mount stayed busy");
            std::thread::sleep(Duration::from_millis(20));
        }
        self.closed.store(true, Ordering::SeqCst);
        for thread in self.threads.drain(..) {
            assert!(matches!(thread.join().unwrap(), Ok(())));
        }
        fs::remove_dir_all(&self.scratch).unwrap();
        assert_eq!(self.before.leaked_since(), Vec::<PathBuf>::new());
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // A test that failed leaves its mount: abort it, so that no
        // thread stays blocked in it, and remove what it left.
        if !self.closed.swap(true, Ordering::SeqCst) {
            force_unmount(&self.mnt);
            let _ = fs::remove_dir_all(&self.scratch);
        }
    }
}

/// The paths of a commit as strings, the root as the empty one.
fn paths(commit: &Commit) -> Vec<String> {
    commit.paths.keys().map(|path| String::from_utf8(path.clone()).unwrap()).collect()
}

/// The names in a directory of the model, in git's tree order.
fn children(commit: &Commit, dir: &str) -> Vec<String> {
    let mut found: Vec<(String, hr_core::Mode)> = paths(commit)
        .into_iter()
        .filter(|path| !path.is_empty())
        .filter_map(|path| {
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", &path));
            let mode = commit.at(&path).entry.as_ref().unwrap().as_ref().mode();
            (parent == dir).then(|| (name.to_owned(), mode))
        })
        .collect();
    found.sort_by(|(a, a_mode), (b, b_mode)| {
        tree_order_cmp(a.as_bytes(), *a_mode, b.as_bytes(), *b_mode)
    });
    found.into_iter().map(|(name, _)| name).collect()
}

fn os_error<T: std::fmt::Debug>(result: std::io::Result<T>) -> Option<i32> {
    result.expect_err("the call must fail").raw_os_error()
}

/// Run `python3 -c <code> <path>` and return its exit status and what it
/// printed: how a test makes a system call std has no name for.
fn python(code: &str, path: &Path) -> (i32, String) {
    let output = Command::new("python3").arg("-c").arg(code).arg(path).output().unwrap();
    (output.status.code().unwrap(), String::from_utf8(output.stdout).unwrap().trim().to_owned())
}

#[test]
fn the_kernel_reports_the_stat_contract_and_the_content() {
    let Some(mounted) = Mounted::open("stat", 4) else { return };
    let (one, two) = (mounted.fx.one.clone(), mounted.fx.two.clone());
    let mut checked = 0;
    for commit in [&one, &two] {
        let root = mounted.root(commit);
        for path in paths(commit) {
            let full = if path.is_empty() { root.clone() } else { root.join(&path) };
            let meta = fs::symlink_metadata(&full).unwrap();
            let want = commit.stat_in(&path, *VIEW);
            let directory = meta.is_dir();
            // Every field lstat reports, against the contract.
            assert_eq!(meta.ino(), want.ino, "{path}: st_ino");
            assert_eq!(meta.mode(), want.mode, "{path}: st_mode");
            assert_eq!(meta.size(), want.size, "{path}: st_size");
            assert_eq!((meta.mtime(), meta.mtime_nsec()), (want.mtime_sec, 0), "{path}: st_mtime");
            assert_eq!((meta.ctime(), meta.ctime_nsec()), (want.ctime_sec, 0), "{path}: st_ctime");
            assert_eq!((meta.uid(), meta.gid()), (want.uid, want.gid), "{path}: owner");
            assert_eq!(meta.nlink(), if directory { 2 } else { 1 }, "{path}: st_nlink");
            assert_eq!(meta.blksize(), 4096, "{path}: st_blksize");
            assert_eq!(meta.blocks(), want.size.div_ceil(512), "{path}: st_blocks");
            assert_eq!((meta.atime(), meta.atime_nsec()), (want.mtime_sec, 0), "{path}: st_atime");
            checked += 1;

            let expected = commit.at(&path);
            if directory {
                // The listing: names, order, inode numbers and types.
                let listing: Vec<fs::DirEntry> =
                    fs::read_dir(&full).unwrap().map(Result::unwrap).collect();
                let names: Vec<String> =
                    listing.iter().map(|entry| entry.file_name().into_string().unwrap()).collect();
                assert_eq!(names, children(commit, &path), "{path}: listing");
                for entry in &listing {
                    let child = entry.path();
                    let child_meta = fs::symlink_metadata(&child).unwrap();
                    assert_eq!(entry.ino(), child_meta.ino(), "{}: d_ino", child.display());
                    let kind = entry.file_type().unwrap();
                    assert_eq!(kind, child_meta.file_type(), "{}: d_type", child.display());
                }
            } else if let (Some(content), true) = (&expected.content, expected.present) {
                if meta.file_type().is_symlink() {
                    let target = fs::read_link(&full).unwrap();
                    assert_eq!(target.to_str().unwrap().as_bytes(), content.as_slice(), "{path}");
                } else {
                    assert!(fs::read(&full).unwrap() == *content, "{path}: content");
                }
            }
        }
    }
    assert_eq!(checked, one.paths.len() + two.paths.len());
    assert!(checked > 630);
    // The view and the mount root.
    let view = fs::symlink_metadata(mounted.mnt.join(VIEW.to_string())).unwrap();
    assert_eq!((view.uid(), view.gid(), view.mode()), (VIEW.uid, VIEW.gid, 0o040_755));
    let top = fs::symlink_metadata(&mounted.mnt).unwrap();
    assert_eq!((top.ino(), top.uid(), top.gid(), top.mode()), (1, 0, 0, 0o040_755));
    // Neither lists anything: a commit is reached by name.
    assert_eq!(fs::read_dir(&mounted.mnt).unwrap().count(), 0);
    assert_eq!(fs::read_dir(mounted.mnt.join(VIEW.to_string())).unwrap().count(), 0);

    // A file unchanged between the commits is one inode; the kernel
    // read its content once.
    let shared = |commit: &Commit| fs::metadata(mounted.root(commit).join("big.bin")).unwrap();
    assert_eq!((shared(&one).ino(), shared(&one).dev()), (shared(&two).ino(), shared(&two).dev()));
    println!(
        "KERNEL-FACT lstat of {checked} paths equals hr_core::StatFields in every field; \
         eio={} lookups={} readdirplus={} reads={} getattr={}",
        mounted.count(Counter::SnapfsEio),
        mounted.count(Counter::SnapfsLookup),
        mounted.count(Counter::SnapfsReaddirplus),
        mounted.count(Counter::SnapfsRead),
        mounted.count(Counter::SnapfsGetattr),
    );
    assert_eq!(mounted.count(Counter::SnapfsEio), 0);
    mounted.close();
}

/// The rootless tier has one owner. A view of any other is not there:
/// the kernel would show its files as the overflow id (65534), which no
/// index was baked for and no overlay could copy up as.
#[test]
fn a_view_of_an_owner_that_does_not_exist_here_is_absent() {
    if let Some(why) = hr_testkit::privilege::skip_unless_one_identity(
        "a snapfs that refuses the view of an unmapped owner",
    ) {
        println!("{why}");
        return;
    }
    let Some(mounted) = Mounted::open("owners", 2) else { return };
    let one = mounted.fx.one.clone();
    let own = fs::symlink_metadata(mounted.root(&one)).unwrap();
    assert_eq!((own.uid(), own.gid()), (VIEW.uid, VIEW.gid));
    for other in [support::VIEW, hr_common::View { uid: VIEW.uid, gid: 1001, ..*VIEW }] {
        assert_ne!(other, *VIEW);
        for _ in 0..2 {
            let error = fs::symlink_metadata(mounted.mnt.join(other.to_string())).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::NotFound, "{other}: {error}");
        }
        let commit = mounted.mnt.join(other.to_string()).join(one.id.to_string());
        assert_eq!(fs::symlink_metadata(commit).unwrap_err().kind(), ErrorKind::NotFound);
    }
    assert_eq!(mounted.count(Counter::SnapfsEio), 0);
    mounted.close();
}

#[test]
fn the_kernel_caches_what_is_final_and_asks_again_for_what_is_not() {
    let Some(mounted) = Mounted::open("cache", 2) else { return };
    let one = mounted.fx.one.clone();
    let root = mounted.root(&one);
    let absent =
        |path: &Path| fs::symlink_metadata(path).unwrap_err().kind() == ErrorKind::NotFound;

    // An entry and its attributes never expire: three more lstats of a
    // path, and of everything on the way to it, send nothing.
    fs::symlink_metadata(root.join("src/main.rs")).unwrap();
    let before = mounted.roundtrips();
    for _ in 0..3 {
        assert_eq!(fs::symlink_metadata(root.join("src/main.rs")).unwrap().size(), 13);
        assert!(fs::symlink_metadata(root.join("src")).unwrap().is_dir());
    }
    println!("KERNEL-FACT cached entry: {} requests for 6 lstats", mounted.roundtrips() - before);
    assert_eq!(mounted.roundtrips(), before);

    // A name a tree does not have is asked for once.
    let (lookups, negative) =
        (mounted.count(Counter::SnapfsLookup), mounted.count(Counter::SnapfsLookupNegative));
    for _ in 0..3 {
        assert!(absent(&root.join(".gitignore")));
        assert!(absent(&root.join("sub/anything")));
    }
    let asked = mounted.count(Counter::SnapfsLookup) - lookups;
    println!("KERNEL-FACT negative entry: {asked} LOOKUPs for 6 lstats of 2 absent names");
    // `sub` itself is looked up once, then each absent name once.
    assert_eq!(asked, 3);
    assert_eq!(mounted.count(Counter::SnapfsLookupNegative) - negative, 2);

    // A commit that is not complete, and a view of another contract, are
    // absent without being cached: every lstat asks again.
    let view = mounted.mnt.join(VIEW.to_string());
    let later = support::store_commit(
        &mounted.fx.trees,
        &mounted.fx.blobs,
        Oid::from_bytes([0xc9; 20]),
        &[support::Item::File("only".into(), b"here\n".to_vec())],
    );
    let lookups = mounted.count(Counter::SnapfsLookup);
    for _ in 0..3 {
        assert!(absent(&view.join(later.id.to_string())));
        assert!(absent(&mounted.mnt.join("v2-1000-1001")));
    }
    let asked = mounted.count(Counter::SnapfsLookup) - lookups;
    println!("KERNEL-FACT uncached ENOENT: {asked} LOOKUPs for 6 lstats");
    assert_eq!(asked, 6);
    // The commit appears as soon as its closure is complete.
    mounted.fx.catalog.complete(&later);
    assert_eq!(fs::read(view.join(later.id.to_string()).join("only")).unwrap(), b"here\n");

    // EIO is not cached either: a commit whose trees are missing fails
    // each time it is asked.
    let hollow = Commit {
        id: Oid::from_bytes([0xdd; 20]),
        root: Oid::from_bytes([0xee; 20]),
        paths: std::collections::BTreeMap::new(),
    };
    mounted.fx.catalog.complete(&hollow);
    let hollow_root = view.join(hollow.id.to_string());
    assert!(fs::symlink_metadata(&hollow_root).unwrap().is_dir());
    let eio = mounted.count(Counter::SnapfsEio);
    for _ in 0..3 {
        assert_eq!(os_error(fs::symlink_metadata(hollow_root.join("x"))), Some(5));
    }
    // The directory opens with no request; its first entry is the error.
    assert_eq!(os_error(fs::read_dir(&hollow_root).unwrap().next().unwrap()), Some(5));
    println!(
        "KERNEL-FACT uncached EIO: {} EIO replies for 3 lstats and 1 readdir",
        mounted.count(Counter::SnapfsEio) - eio
    );
    assert_eq!(mounted.count(Counter::SnapfsEio) - eio, 4);

    // Opens: answered ENOSYS once per kind, then never sent; no RELEASE
    // at all. A close sends one FLUSH, answered ENOSYS, then none.
    for _ in 0..5 {
        assert_eq!(fs::read(root.join("README.md")).unwrap(), b"hello\n");
        assert_eq!(fs::read_dir(root.join("src")).unwrap().count(), 4);
    }
    println!(
        "KERNEL-FACT zero-message opens: open={} opendir={} release={} other={}",
        mounted.count(Counter::SnapfsOpen),
        mounted.count(Counter::SnapfsOpendir),
        mounted.count(Counter::SnapfsRelease),
        mounted.count(Counter::SnapfsOther),
    );
    assert_eq!(mounted.count(Counter::SnapfsOpen), 1);
    assert_eq!(mounted.count(Counter::SnapfsOpendir), 1);
    assert_eq!(mounted.count(Counter::SnapfsRelease), 0);
    // FLUSH, and STATX when a caller asks for more than the basic
    // fields: each answered ENOSYS once.
    assert!(mounted.count(Counter::SnapfsOther) <= 2);

    // Extended attributes: the first GETXATTR and the first LISTXATTR are
    // answered ENOSYS; the caller sees EOPNOTSUPP, then and afterwards,
    // and the kernel asks no more.
    let get = "import os, sys\ntry:\n    os.getxattr(sys.argv[1], 'user.hyperrepo', follow_symlinks=False)\n    print(0)\nexcept OSError as error:\n    print(error.errno)";
    let list = "import os, sys\ntry:\n    print(len(os.listxattr(sys.argv[1], follow_symlinks=False)))\nexcept OSError as error:\n    print(error.errno)";
    let xattr = mounted.count(Counter::SnapfsXattr);
    let mut seen = Vec::new();
    for path in ["README.md", "src/main.rs", "src"] {
        seen.push(python(get, &root.join(path)).1);
        seen.push(python(list, &root.join(path)).1);
    }
    let asked = mounted.count(Counter::SnapfsXattr) - xattr;
    println!("KERNEL-FACT xattr answered ENOSYS: callers saw errno {seen:?}; {asked} requests");
    assert!(seen.iter().all(|errno| errno == "95"), "{seen:?}");
    assert_eq!(asked, 2);
    mounted.close();
}

/// Answer every parked READ with the content the model has for it, as a
/// fetch would, until `stop` is set.
fn fetcher(fx: &Fixture, stop: &Arc<AtomicBool>) -> JoinHandle<u64> {
    let mut contents: HashMap<ContentId, Vec<u8>> = HashMap::new();
    for expected in fx.one.paths.values().chain(fx.two.paths.values()) {
        if let Some(content) = &expected.content {
            contents.insert(content_id_of(&ContentId::Blob(Oid::ZERO), content), content.clone());
            contents.insert(content_id_of(&ContentId::Lfs(Sha256::ZERO), content), content.clone());
        }
    }
    let (misses, stop) = (Arc::clone(&fx.misses), Arc::clone(stop));
    std::thread::spawn(move || {
        let mut encoder = BlobEncoder::new();
        let mut fetched = 0;
        while !stop.load(Ordering::SeqCst) {
            for (miss, read) in misses.take() {
                let encoded = encoder.encode(&miss.id, &contents[&miss.id]).unwrap();
                read.complete(MissOutcome::Frame(Arc::from(encoded.frame().as_bytes())));
                fetched += 1;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        fetched
    })
}

/// End every READ that parks until `reader` returns, and say how many
/// there were.
fn end_reads<T>(
    mounted: &Mounted,
    reader: &JoinHandle<T>,
    mut end: impl FnMut(Miss, ParkedRead),
) -> u64 {
    let mut ended = 0;
    while !reader.is_finished() {
        for (miss, read) in mounted.fx.misses.take() {
            end(miss, read);
            ended += 1;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    ended
}

#[test]
fn a_read_of_an_absent_blob_waits_for_its_fetch_and_an_error_is_not_cached() {
    let Some(mounted) = Mounted::open("miss", 2) else { return };
    let one = mounted.fx.one.clone();
    let path = mounted.root(&one).join("src/later.rs");
    let content = one.at("src/later.rs").content.clone().unwrap();
    let read = |path: &Path| {
        let path = path.to_path_buf();
        std::thread::spawn(move || fs::read(path))
    };

    // The reader blocks for as long as the fetch takes; the fetch fails;
    // the reader sees EIO. The kernel reads ahead and, when that READ
    // fails, reads the page once more for the caller: both are parked,
    // and both fail.
    let reader = read(&path);
    let failed = end_reads(&mounted, &reader, |miss, parked| {
        assert_eq!((miss.commit, miss.parent_tree), (one.id, Some(one.root)));
        parked.complete(MissOutcome::Failed);
    });
    assert_eq!(os_error(reader.join().unwrap()), Some(5));
    println!(
        "KERNEL-FACT one read() of an absent blob whose fetch fails: {failed} READs, then EIO"
    );
    assert!((1..=2).contains(&failed), "{failed} READs");

    // The error was not cached: the next read asks again, and gets the
    // content when the fetch delivers it.
    let reader = read(&path);
    let mut encoder = BlobEncoder::new();
    let delivered = end_reads(&mounted, &reader, |miss, parked| {
        let encoded = encoder.encode(&miss.id, &content).unwrap();
        parked.complete(MissOutcome::Frame(Arc::from(encoded.frame().as_bytes())));
    });
    assert_eq!(reader.join().unwrap().unwrap(), content);
    assert_eq!(delivered, 1);

    // The content is in the page cache now: no further READ.
    let reads = mounted.count(Counter::SnapfsRead);
    assert_eq!(fs::read(&path).unwrap(), content);
    println!(
        "KERNEL-FACT parked READ: EIO not cached, content cached; parked={} reads after={}",
        mounted.count(Counter::SnapfsMissParked),
        mounted.count(Counter::SnapfsRead) - reads
    );
    assert_eq!(mounted.count(Counter::SnapfsRead), reads);
    assert_eq!(mounted.count(Counter::SnapfsMissParked), failed + delivered);
    mounted.close();
}

#[test]
fn warm_passes_of_find_and_rg_send_nothing() {
    let Some(mounted) = Mounted::open("warm", 4) else { return };
    let one = mounted.fx.one.clone();
    let root = mounted.root(&one);
    let stop = Arc::new(AtomicBool::new(false));
    let fetching = fetcher(&mounted.fx, &stop);
    let files = paths(&one).iter().filter(|path| one.at(path).content.is_some()).count();

    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let kernel = kernel.trim();
    // Each tool is run until two passes send equal counts (the fixed
    // point the budget is defined at); every pass is printed.
    let run = |tool: &str, args: &[&str]| {
        let mut passes: Vec<u64> = Vec::new();
        loop {
            let before = mounted.roundtrips();
            let output = Command::new(tool).args(args).arg(&root).output().unwrap();
            assert!(output.stderr.is_empty(), "{}", String::from_utf8_lossy(&output.stderr));
            let lines = output.stdout.split(|byte| *byte == b'\n').filter(|l| !l.is_empty());
            passes.push(mounted.roundtrips() - before);
            let (count, last) = (passes.len(), passes[passes.len() - 1]);
            println!(
                "RESULT snapfs_mount_{tool}_requests {last} requests pass={count},\
                 files={files},output_lines={},fixture=tests/support,kernel={kernel}",
                lines.count()
            );
            if count >= 2 && passes[count - 2] == last {
                return passes;
            }
            assert!(count < 8, "{tool} does not reach a fixed point: {passes:?}");
        }
    };
    let find = run("find", &[]);
    let rg = run("rg", &["-j1", "-l", "--no-ignore", "--hidden", "quick brown"]);
    stop.store(true, Ordering::SeqCst);
    let fetched = fetching.join().unwrap();
    println!(
        "KERNEL-FACT warm passes: find {find:?}, rg {rg:?} requests per pass; \
         {fetched} blobs fetched on the way; statfs={} other={} eio={}",
        mounted.count(Counter::SnapfsStatfs),
        mounted.count(Counter::SnapfsOther),
        mounted.count(Counter::SnapfsEio),
    );
    // B-WARM-DAEMON-ROUNDTRIPS: 0 for rg and at most 1 for find, here on
    // the small fixture of these tests.
    assert!(find[find.len() - 1] <= 1, "find: {find:?}");
    assert_eq!(rg[rg.len() - 1], 0, "rg: {rg:?}");
    assert_eq!(mounted.count(Counter::SnapfsEio), 0);
    mounted.close();
}
