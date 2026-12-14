//! The write protocol, observed at the system calls (Linux).
//!
//! FORMAT.md, "Publishing a file": the writer writes the whole file under
//! a temporary name, calls `fsync` on it, renames it to its final name
//! and calls `fsync` on the directory; a batch is acknowledged only after
//! the last step; a compaction removes what it replaced only after that.
//! The crash tests build the directory states a crash can leave and open
//! them. They cannot tell whether a sync was called: with every `fsync`
//! turned into a call that does nothing, all of them pass (the quorum
//! review of 2026-11-22 showed that with a preloaded library).
//!
//! Here the calls themselves are recorded. This binary defines the C
//! functions `fsync`, `fdatasync`, `rename` and `unlink`; the standard
//! library's calls of these names are bound to the definitions below,
//! which note the call and then make the real system call. A test fails
//! when a sync is missing, doubled, or on the wrong side of a rename or
//! of a removal.

#![cfg(target_os = "linux")]
// The four C functions below replace the C library's for this binary.
#![allow(unsafe_code)]
// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::ffi::{CStr, c_char, c_int};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hr_store::{BlobStore, CompactOptions, TreeStore};

use common::{TempDir, content_id, synthetic_blob, synthetic_tree};

/// One call that matters to durability, with the path it was made on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Sync(PathBuf),
    Rename(PathBuf, PathBuf),
    Unlink(PathBuf),
}

/// Every call of this process, in order. Tests read the part made on
/// their own directory, so tests on other threads do not disturb them.
static CALLS: Mutex<Vec<Call>> = Mutex::new(Vec::new());

fn note(call: Call) {
    CALLS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(call);
}

/// The path an open descriptor leads to.
fn path_of(fd: c_int) -> PathBuf {
    std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap_or_default()
}

/// The path a C string names.
///
/// # Safety
/// `path` is a NUL-terminated string, as the callers of `rename` and
/// `unlink` must pass.
unsafe fn path_at(path: *const c_char) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: the caller's contract.
    let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

/// `fsync(2)`, noted. `File::sync_all` calls this.
#[unsafe(no_mangle)]
extern "C" fn fsync(fd: c_int) -> c_int {
    note(Call::Sync(path_of(fd)));
    // SAFETY: the system call itself, with the caller's descriptor.
    let result = unsafe { libc::syscall(libc::SYS_fsync, fd) };
    c_int::try_from(result).unwrap_or(-1)
}

/// `fdatasync(2)`, noted like `fsync`. `File::sync_data` calls this; the
/// store does not use it, and a test would see it if it started to.
#[unsafe(no_mangle)]
extern "C" fn fdatasync(fd: c_int) -> c_int {
    note(Call::Sync(path_of(fd)));
    // SAFETY: the system call itself, with the caller's descriptor.
    let result = unsafe { libc::syscall(libc::SYS_fdatasync, fd) };
    c_int::try_from(result).unwrap_or(-1)
}

/// `rename(2)`, noted. `std::fs::rename` calls this.
///
/// # Safety
/// Both arguments are NUL-terminated strings.
#[unsafe(no_mangle)]
unsafe extern "C" fn rename(from: *const c_char, to: *const c_char) -> c_int {
    // SAFETY: the caller's contract; renameat with AT_FDCWD is rename.
    unsafe {
        note(Call::Rename(path_at(from), path_at(to)));
        libc::renameat(libc::AT_FDCWD, from, libc::AT_FDCWD, to)
    }
}

/// `unlink(2)`, noted. `std::fs::remove_file` calls this.
///
/// # Safety
/// The argument is a NUL-terminated string.
#[unsafe(no_mangle)]
unsafe extern "C" fn unlink(path: *const c_char) -> c_int {
    // SAFETY: the caller's contract; unlinkat with AT_FDCWD is unlink.
    unsafe {
        note(Call::Unlink(path_at(path)));
        libc::unlinkat(libc::AT_FDCWD, path, 0)
    }
}

/// A path below `root` as the tests name it: relative, `.` for `root`
/// itself, and every temporary file as `tmp.<extension>`.
fn name_in(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    if relative.as_os_str().is_empty() {
        return Some(".".to_owned());
    }
    let name = relative.to_str()?;
    match (name.starts_with("tmp-"), name.rsplit_once('.')) {
        (true, Some((_, extension))) => Some(format!("tmp.{extension}")),
        _ => Some(name.to_owned()),
    }
}

/// Runs `body` and returns the calls it made on paths at or below `root`,
/// as text: `sync <path>`, `rename <from> <to>`, `unlink <path>`.
fn calls_during<T>(root: &Path, body: impl FnOnce() -> T) -> (T, Vec<String>) {
    let from = CALLS.lock().unwrap().len();
    let value = body();
    let calls: Vec<Call> = CALLS.lock().unwrap()[from..].to_vec();
    let text = calls
        .iter()
        .filter_map(|call| match call {
            Call::Sync(path) => Some(format!("sync {}", name_in(root, path)?)),
            Call::Rename(from, to) => {
                Some(format!("rename {} {}", name_in(root, from)?, name_in(root, to)?))
            }
            Call::Unlink(path) => Some(format!("unlink {}", name_in(root, path)?)),
        })
        .collect();
    (value, text)
}

/// A directory of one test, and its path with every symbolic link
/// resolved: the kernel reports the path of a descriptor that way, and
/// the calls are matched by path.
fn scratch(label: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new(label);
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

fn position(calls: &[String], call: &str) -> usize {
    let found: Vec<usize> =
        calls.iter().enumerate().filter(|(_, c)| *c == call).map(|(at, _)| at).collect();
    assert_eq!(found.len(), 1, "`{call}` exactly once in {calls:#?}");
    found[0]
}

/// The definitions above are the ones the standard library calls. Without
/// this, a build that binds `File::sync_all` to the C library directly
/// would make every other test here fail for the wrong reason.
#[test]
fn the_calls_of_the_standard_library_are_seen() {
    let (_dir, root) = scratch("sync-hook");
    let path = root.join("a");
    let ((), calls) = calls_during(&root, || {
        let file = std::fs::File::create(&path).unwrap();
        file.sync_all().unwrap();
        file.sync_data().unwrap();
        std::fs::rename(&path, root.join("b")).unwrap();
        std::fs::remove_file(root.join("b")).unwrap();
        std::fs::File::open(&root).unwrap().sync_all().unwrap();
    });
    assert_eq!(calls, ["sync a", "sync a", "rename a b", "unlink b", "sync ."]);
}

/// A new store: every directory the open creates is synced into its
/// parent, and the store directory after the lock file was created.
#[test]
fn a_new_store_directory_is_made_durable() {
    let (_dir, root) = scratch("sync-open");
    let dir = root.join("node").join("trees");
    let (store, calls) = calls_during(&root, || TreeStore::open(&dir).unwrap());
    assert_eq!(calls, ["sync .", "sync node", "sync node/trees"]);
    drop(store);
    // An open of a store that exists creates nothing and syncs nothing.
    let (store, calls) = calls_during(&root, || TreeStore::open(&dir).unwrap());
    assert_eq!(calls, Vec::<String>::new());
    drop(store);
}

#[test]
fn a_tree_batch_is_synced_renamed_and_made_durable_in_that_order() {
    let (_dir, root) = scratch("sync-tree");
    let store = TreeStore::open(&root).unwrap();
    let (report, calls) = calls_during(&root, || {
        let mut batch = store.batch().unwrap();
        batch.add(&synthetic_tree(1, 4).record()).unwrap();
        batch.commit().unwrap()
    });
    assert_eq!(report.run, Some(1));
    // The file, its name, the directory: and the commit returned after.
    assert_eq!(calls, ["sync tmp.run", "rename tmp.run 0000000001.run", "sync ."]);

    // A batch of nothing new writes and syncs nothing.
    let ((), calls) = calls_during(&root, || {
        let mut batch = store.batch().unwrap();
        assert!(!batch.add(&synthetic_tree(1, 4).record()).unwrap());
        batch.commit().unwrap();
    });
    assert_eq!(calls, Vec::<String>::new());
}

#[test]
fn a_tree_compaction_removes_its_inputs_after_the_directory_sync() {
    let (_dir, root) = scratch("sync-tree-compaction");
    let store = TreeStore::open(&root).unwrap();
    for seed in 1..=2 {
        let mut batch = store.batch().unwrap();
        batch.add(&synthetic_tree(seed, 4).record()).unwrap();
        batch.commit().unwrap();
    }
    let (report, calls) = calls_during(&root, || store.compact_all().unwrap());
    assert_eq!(report.run, Some(3));
    assert_eq!(calls.len(), 5, "{calls:#?}");
    assert_eq!(calls[..3], ["sync tmp.run", "rename tmp.run 0000000003.run", "sync ."]);
    let mut removed = calls[3..].to_vec();
    removed.sort();
    assert_eq!(removed, ["unlink 0000000001.run", "unlink 0000000002.run"]);
}

#[test]
fn a_blob_batch_is_synced_renamed_and_made_durable_in_that_order() {
    let (_dir, root) = scratch("sync-blob");
    let store = BlobStore::open(&root).unwrap();
    let content = synthetic_blob(7, 900);
    let (report, calls) = calls_during(&root, || {
        let mut batch = store.batch().unwrap();
        batch.add(&content_id(&content, false), &content).unwrap();
        batch.commit().unwrap()
    });
    assert_eq!(report.segment.map(|segment| segment.number), Some(1));
    assert_eq!(calls, ["sync tmp.seg", "rename tmp.seg 0000000001.seg", "sync ."]);
}

/// A compaction that merges segments and replaces an index run: every
/// new file is synced before it is renamed, the segment gets its name
/// before the index run that names it, one directory sync follows the
/// last rename, and nothing is removed before that sync.
#[test]
fn a_blob_compaction_syncs_before_it_renames_and_removes_last() {
    let (_dir, root) = scratch("sync-blob-compaction");
    let store = BlobStore::open(&root).unwrap();
    let merge_all = CompactOptions { merge_segments_below: u64::MAX, ..CompactOptions::default() };
    let add = |seed: u64| {
        let content = synthetic_blob(seed, 900);
        let mut batch = store.batch().unwrap();
        batch.add(&content_id(&content, false), &content).unwrap();
        batch.commit().unwrap();
    };
    add(1);
    // Index only: segment 1 stays, index run 2 covers it.
    let index_only = CompactOptions { merge_segments_below: 0, ..CompactOptions::default() };
    let (report, calls) = calls_during(&root, || store.compact(&index_only).unwrap());
    assert!(report.index_rebuilt);
    assert_eq!(calls, ["sync tmp.idx", "rename tmp.idx 0000000002.idx", "sync ."]);

    add(2);
    // Segments 1 and 3 are merged into 4; index run 5 replaces 2.
    let (report, calls) = calls_during(&root, || store.compact(&merge_all).unwrap());
    assert_eq!((report.merged_segments, report.new_segments, report.merged_index_runs), (2, 1, 1));
    let sync_segment = position(&calls, "sync tmp.seg");
    let sync_index = position(&calls, "sync tmp.idx");
    let name_segment = position(&calls, "rename tmp.seg 0000000004.seg");
    let name_index = position(&calls, "rename tmp.idx 0000000005.idx");
    let sync_directory = position(&calls, "sync .");
    assert!(sync_segment < name_segment && sync_index < name_index, "{calls:#?}");
    assert!(name_segment < name_index, "the index run is named after its segment: {calls:#?}");
    assert_eq!(sync_directory, name_index + 1, "{calls:#?}");
    let mut removed = calls[sync_directory + 1..].to_vec();
    removed.sort();
    assert_eq!(
        removed,
        ["unlink 0000000001.seg", "unlink 0000000002.idx", "unlink 0000000003.seg"],
        "{calls:#?}"
    );
    assert!(calls[..sync_directory].iter().all(|call| !call.starts_with("unlink")), "{calls:#?}");
}

/// FORMAT.md, "Directories and file names": a writer that removes an
/// index run of no use, when that run carries the highest number of the
/// directory, first writes the number into `LOCK` and calls `fsync` on
/// `LOCK`. Without that sync a crash after the removal could leave a
/// directory in which the number is free again. Found untested by the
/// quorum review of 2026-11-22, round 3 (T25-r3-evidence).
#[test]
fn an_open_syncs_the_lock_file_before_it_removes_the_highest_number() {
    use std::os::unix::fs::FileExt;

    let (_dir, root) = scratch("sync-lock");
    let dir = root.join("blobs");
    let store = BlobStore::open(&dir).unwrap();
    let content = synthetic_blob(7, 900);
    let mut batch = store.batch().unwrap();
    batch.add(&content_id(&content, false), &content).unwrap();
    let segment = batch.commit().unwrap().segment.unwrap();
    let index_only = CompactOptions { merge_segments_below: 0, ..CompactOptions::default() };
    assert!(store.compact(&index_only).unwrap().index_rebuilt);
    drop(store);

    // One bit of the segment's trailer: the next open sets segment 1
    // aside, and index run 2, the highest number, covers nothing that
    // exists.
    let file = std::fs::OpenOptions::new().read(true).write(true).open(&segment.path).unwrap();
    let at = segment.file_bytes - 20;
    let mut byte = [0u8; 1];
    file.read_exact_at(&mut byte, at).unwrap();
    byte[0] ^= 0x01;
    file.write_all_at(&byte, at).unwrap();
    drop(file);

    let (store, calls) = calls_during(&root, || BlobStore::open(&dir).unwrap());
    assert_eq!(
        calls,
        [
            "sync blobs/LOCK",
            "unlink blobs/0000000002.idx",
            "rename blobs/0000000001.seg blobs/0000000001.seg.damaged"
        ]
    );
    assert_eq!(std::fs::read(dir.join("LOCK")).unwrap(), b"0000000002\n");
    drop(store);
}
