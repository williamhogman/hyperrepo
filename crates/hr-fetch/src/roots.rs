//! The roots file: which commits can be mounted.
//!
//! A commit directory appears in snapfs when the tree closure of its root
//! is complete in the store (architecture, section 5.1). `store/roots`
//! records exactly that, and nothing in it is trusted before the trees it
//! names are durable.
//!
//! Format (`hr_common::durable` header, magic `HRROOTS\0`, version 1),
//! then fixed 56-byte records, appended:
//!
//! ```text
//! 0   commit      20 bytes
//! 20  root_tree   20 bytes
//! 40  flags       u32le   bit 0: closure complete
//! 44  reserved    u32le   zero
//! 48  checksum    u64le   checksum64 of bytes 0..48
//! ```
//!
//! Rules:
//!
//! - The file is created once, with its header synced, off any request
//!   path. A file shorter than its header, or with a damaged header, is
//!   therefore damage and is refused, never read as an empty set.
//! - A record is appended only after the tree batch that completed the
//!   closure has committed, which syncs (hr-store rule 1). The append
//!   itself is not synced: after a power loss a missing record costs one
//!   closure delta, which the have roots keep small.
//! - A commit has one record: a second mark with the same root writes
//!   nothing, and another root is refused. A commit leaves the file in
//!   one way, the rewrite of collection ([`Roots::drop_commits`]).
//! - A reader drops a torn or damaged tail and reports it
//!   ([`Roots::dropped_tail_bytes`]); it never treats a damaged record as
//!   complete. The tail starts at the first record that is cut short or
//!   fails its checksum: what follows it cannot be trusted to be aligned.
//! - A record whose checksum holds and whose flags or reserved field this
//!   version does not define is not a torn write: the file is refused.
//! - Collection rewrites the file through a temporary name and a rename.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use arc_swap::ArcSwap;
use hr_common::durable::{
    Durability, DurableError, FileKind, HEADER_LEN, checksum64, write_atomic,
};
use hr_core::Oid;

use crate::fetcher::FetchError;

/// The file kind of `store/roots`.
pub const ROOTS_FILE: FileKind = FileKind { magic: *b"HRROOTS\0", name: "roots", version: 1 };

/// Size of one record.
pub const ROOT_RECORD_LEN: usize = 56;

/// Bytes before the first record: the common header and nothing else.
const ROOTS_HEADER_LEN: u32 = 32;
const _: () = assert!(ROOTS_HEADER_LEN as usize == HEADER_LEN);

/// Flag bit 0: the closure of the root is complete in the tree store.
/// No other bit is defined.
const FLAG_COMPLETE: u32 = 1;

/// The complete commits at one moment. Replaced as a whole on every
/// change, so that readers load it without a lock.
#[derive(Debug, Clone, Default)]
struct RootSet {
    /// Commit to its root tree and the order number of its mark.
    by_commit: HashMap<Oid, (Oid, u64)>,
    /// The order number of the next mark.
    next: u64,
}

impl RootSet {
    fn insert(&mut self, commit: Oid, root_tree: Oid) {
        self.by_commit.insert(commit, (root_tree, self.next));
        self.next += 1;
    }

    /// Commit and root tree, oldest mark first.
    fn in_order(&self) -> Vec<(Oid, Oid)> {
        let mut all: Vec<(u64, Oid, Oid)> = self
            .by_commit
            .iter()
            .map(|(commit, (root_tree, order))| (*order, *commit, *root_tree))
            .collect();
        all.sort_unstable_by_key(|(order, _, _)| *order);
        all.into_iter().map(|(_, commit, root_tree)| (commit, root_tree)).collect()
    }
}

/// The append handle and the length of the file's valid part.
#[derive(Debug)]
struct Writer {
    file: File,
    len: u64,
}

/// The set of mountable commits. One writer (the fetcher inside snapfs);
/// any number of readers in that process. The agent learns of a new root
/// through the reply to `EnsureSnapshot`, not by reading this file.
#[derive(Debug)]
pub struct Roots {
    path: PathBuf,
    set: ArcSwap<RootSet>,
    writer: Mutex<Writer>,
    dropped_tail: u64,
}

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> DurableError {
    let path = path.to_path_buf();
    move |source| DurableError::Io { op, path, source }
}

fn encode(commit: &Oid, root_tree: &Oid, flags: u32) -> [u8; ROOT_RECORD_LEN] {
    let mut record = [0u8; ROOT_RECORD_LEN];
    record[..20].copy_from_slice(commit.as_bytes());
    record[20..40].copy_from_slice(root_tree.as_bytes());
    record[40..44].copy_from_slice(&flags.to_le_bytes());
    let sum = checksum64(&record[..48]);
    record[48..].copy_from_slice(&sum.to_le_bytes());
    record
}

/// One record: commit, root tree and flags. `None` when the checksum
/// does not hold.
fn decode(record: &[u8; ROOT_RECORD_LEN]) -> Option<(Oid, Oid, u32, u32)> {
    let (body, sum) = record.split_at(48);
    if sum != checksum64(body).to_le_bytes() {
        return None;
    }
    let commit = Oid::from_slice(&body[..20]).ok()?;
    let root_tree = Oid::from_slice(&body[20..40]).ok()?;
    let word = |at: usize| u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
    Some((commit, root_tree, word(40), word(44)))
}

impl Roots {
    /// Open or create the roots file. A torn tail is dropped.
    ///
    /// A new file is published with its header synced. An existing file
    /// is read once; the part after the last whole, intact record is cut
    /// off, so that later appends follow a valid record.
    pub fn open(path: &Path) -> Result<Roots, DurableError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty())
                {
                    std::fs::create_dir_all(parent).map_err(io_error("create", parent))?;
                }
                let header = ROOTS_FILE.header(ROOTS_HEADER_LEN).to_vec();
                write_atomic(path, &header, Durability::FileAndDirectory)?;
                header
            }
            Err(source) => return Err(io_error("read", path)(source)),
        };
        let mut at = ROOTS_FILE.check(&bytes)?;
        let mut set = RootSet::default();
        while let Some(record) =
            bytes.get(at..).and_then(|rest| rest.first_chunk::<ROOT_RECORD_LEN>())
        {
            let Some((commit, root_tree, flags, reserved)) = decode(record) else { break };
            if reserved != 0 || flags & !FLAG_COMPLETE != 0 {
                return Err(DurableError::Damaged {
                    kind: ROOTS_FILE.name,
                    what: "a record with fields this version does not define",
                });
            }
            if flags & FLAG_COMPLETE != 0 {
                set.insert(commit, root_tree);
            }
            at += ROOT_RECORD_LEN;
        }
        let dropped_tail = (bytes.len() - at) as u64;
        let file = OpenOptions::new().append(true).open(path).map_err(io_error("open", path))?;
        let len = at as u64;
        if dropped_tail > 0 {
            file.set_len(len).map_err(io_error("truncate", path))?;
        }
        Ok(Roots {
            path: path.to_path_buf(),
            set: ArcSwap::from_pointee(set),
            writer: Mutex::new(Writer { file, len }),
            dropped_tail,
        })
    }

    /// Bytes this open cut off the end of the file: a record that was
    /// torn or failed its checksum, and everything after it. Zero for a
    /// clean file. Each lost record costs one closure delta.
    #[must_use]
    pub fn dropped_tail_bytes(&self) -> u64 {
        self.dropped_tail
    }

    /// The root tree of a commit whose closure is complete. Lock-free for
    /// readers: snapfs calls it on the lookup of a commit directory.
    #[must_use]
    pub fn root_of(&self, commit: &Oid) -> Option<Oid> {
        self.set.load().by_commit.get(commit).map(|(root_tree, _)| *root_tree)
    }

    /// Record that the closure of `root_tree`, the root of `commit`, is
    /// complete in the tree store.
    ///
    /// Marking a commit again with the same root writes nothing. A commit
    /// has one root tree: another root for a complete commit is refused
    /// as corrupt and changes nothing.
    pub fn mark_complete(&self, commit: &Oid, root_tree: &Oid) -> Result<(), FetchError> {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let current = self.set.load_full();
        match current.by_commit.get(commit) {
            Some((held, _)) if held == root_tree => return Ok(()),
            Some((held, _)) => {
                return Err(FetchError::Corrupt(format!(
                    "commit {commit} is complete with root tree {held}, not {root_tree}"
                )));
            }
            None => {}
        }
        let record = encode(commit, root_tree, FLAG_COMPLETE);
        if let Err(source) = writer.file.write_all(&record) {
            // A partial record in the middle of the file would misalign
            // every later one: cut the file back to its valid length.
            let _ = writer.file.set_len(writer.len);
            return Err(FetchError::Roots(io_error("append to", &self.path)(source)));
        }
        writer.len += ROOT_RECORD_LEN as u64;
        let mut next = RootSet::clone(&current);
        next.insert(*commit, *root_tree);
        self.set.store(Arc::new(next));
        Ok(())
    }

    /// Up to `limit` complete roots, most recently marked first: the have
    /// roots of the next closure delta. A root tree that several commits
    /// share is listed once.
    #[must_use]
    pub fn recent(&self, limit: usize) -> Vec<Oid> {
        let mut recent = Vec::new();
        for (_, root_tree) in self.set.load().in_order().into_iter().rev() {
            if recent.len() == limit {
                break;
            }
            if !recent.contains(&root_tree) {
                recent.push(root_tree);
            }
        }
        recent
    }

    /// Every complete commit with its root tree, oldest mark first.
    #[must_use]
    pub fn all(&self) -> Vec<(Oid, Oid)> {
        self.set.load().in_order()
    }

    /// Drop commits (collection). The file is rewritten and synced before
    /// any tree of a dropped commit is removed.
    pub fn drop_commits(&self, commits: &[Oid]) -> Result<(), FetchError> {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let current = self.set.load_full();
        let mut next = RootSet::default();
        let mut bytes = ROOTS_FILE.header(ROOTS_HEADER_LEN).to_vec();
        for (commit, root_tree) in current.in_order() {
            if !commits.contains(&commit) {
                bytes.extend_from_slice(&encode(&commit, &root_tree, FLAG_COMPLETE));
                next.insert(commit, root_tree);
            }
        }
        if next.by_commit.len() == current.by_commit.len() {
            return Ok(());
        }
        write_atomic(&self.path, &bytes, Durability::FileAndDirectory)?;
        // The old handle names the file the rename replaced.
        writer.file = OpenOptions::new()
            .append(true)
            .open(&self.path)
            .map_err(io_error("open", &self.path))?;
        writer.len = bytes.len() as u64;
        self.set.store(Arc::new(next));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use hr_common::error::{Classify, ErrorKind};
    use hr_testkit::TempDir;

    use super::*;

    fn oid(byte: u8) -> Oid {
        Oid::from_bytes([byte; 20])
    }

    /// A directory that is removed when the test ends, also when it
    /// fails.
    fn scratch(name: &str) -> TempDir {
        TempDir::new(&format!("hr-fetch-roots-{name}")).unwrap()
    }

    #[test]
    fn marks_survive_a_reopen_and_the_latest_come_first() {
        let dir = scratch("reopen");
        let path = dir.path().join("store/roots");
        let roots = Roots::open(&path).unwrap();
        assert_eq!(
            (roots.all(), roots.recent(16), roots.dropped_tail_bytes()),
            (vec![], vec![], 0)
        );
        assert_eq!(roots.root_of(&oid(1)), None);
        for commit in 1..=5u8 {
            roots.mark_complete(&oid(commit), &oid(commit + 100)).unwrap();
        }
        // Two commits may share a root tree: it is one have root.
        roots.mark_complete(&oid(6), &oid(105)).unwrap();
        // A second mark with the same root writes nothing.
        roots.mark_complete(&oid(2), &oid(102)).unwrap();
        let len = std::fs::metadata(&path).unwrap().len();
        assert_eq!(len, (HEADER_LEN + 6 * ROOT_RECORD_LEN) as u64);
        for roots in [roots, Roots::open(&path).unwrap()] {
            assert_eq!(roots.root_of(&oid(3)), Some(oid(103)));
            assert_eq!(roots.recent(3), [oid(105), oid(104), oid(103)]);
            assert_eq!(roots.recent(16).len(), 5);
            assert_eq!(roots.all().len(), 6);
            assert_eq!(roots.all()[0], (oid(1), oid(101)));
        }
    }

    #[test]
    fn a_commit_has_one_root() {
        let dir = scratch("one-root");
        let roots = Roots::open(&dir.path().join("roots")).unwrap();
        roots.mark_complete(&oid(1), &oid(2)).unwrap();
        let error = roots.mark_complete(&oid(1), &oid(3)).unwrap_err();
        assert_eq!((error.kind(), error.code()), (ErrorKind::Corrupt, "fetch.corrupt"));
        assert_eq!(roots.root_of(&oid(1)), Some(oid(2)));
    }

    #[test]
    fn dropped_commits_are_gone_after_a_rewrite_and_a_reopen() {
        let dir = scratch("drop");
        let path = dir.path().join("roots");
        let roots = Roots::open(&path).unwrap();
        for commit in 1..=4u8 {
            roots.mark_complete(&oid(commit), &oid(commit + 100)).unwrap();
        }
        roots.drop_commits(&[oid(2), oid(4), oid(9)]).unwrap();
        assert_eq!(roots.all(), [(oid(1), oid(101)), (oid(3), oid(103))]);
        // The append handle follows the rewritten file.
        roots.mark_complete(&oid(5), &oid(105)).unwrap();
        // A dropped commit can be marked again.
        roots.mark_complete(&oid(2), &oid(102)).unwrap();
        let reopened = Roots::open(&path).unwrap();
        assert_eq!(reopened.dropped_tail_bytes(), 0);
        assert_eq!(
            reopened.all(),
            [(oid(1), oid(101)), (oid(3), oid(103)), (oid(5), oid(105)), (oid(2), oid(102))]
        );
        assert_eq!(reopened.recent(2), [oid(102), oid(105)]);
        // Nothing but the file is left beside it.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_record_that_is_not_complete_says_nothing_and_unknown_fields_are_refused() {
        let dir = scratch("flags");
        let path = dir.path().join("roots");
        let mut bytes = ROOTS_FILE.header(ROOTS_HEADER_LEN).to_vec();
        bytes.extend_from_slice(&encode(&oid(1), &oid(101), FLAG_COMPLETE));
        bytes.extend_from_slice(&encode(&oid(2), &oid(102), FLAG_COMPLETE));
        // Not complete: says nothing.
        bytes.extend_from_slice(&encode(&oid(3), &oid(103), 0));
        std::fs::write(&path, &bytes).unwrap();
        let roots = Roots::open(&path).unwrap();
        assert_eq!(roots.all(), [(oid(1), oid(101)), (oid(2), oid(102))]);
        drop(roots);

        // Every other flag bit is one this version does not define: no
        // record removes a commit, and none is guessed at.
        for undefined in [2, 4, 1 << 31] {
            let mut with_flag = bytes.clone();
            with_flag.extend_from_slice(&encode(&oid(4), &oid(104), FLAG_COMPLETE | undefined));
            std::fs::write(&path, &with_flag).unwrap();
            let error = Roots::open(&path).unwrap_err();
            assert_eq!(
                (error.kind(), error.code()),
                (ErrorKind::Corrupt, "durable.damaged"),
                "flag {undefined:#x}"
            );
        }
    }

    /// The crash rule of the file: whatever length a crash leaves, a
    /// reader sees exactly the whole records before the cut, never a
    /// commit that was not marked, and the file takes appends again.
    #[test]
    fn a_cut_at_every_byte_keeps_the_whole_records_and_nothing_else() {
        let dir = scratch("cut");
        let path = dir.path().join("roots");
        let roots = Roots::open(&path).unwrap();
        let marked: Vec<(Oid, Oid)> = (1..=4u8).map(|n| (oid(n), oid(n + 100))).collect();
        for (commit, root_tree) in &marked {
            roots.mark_complete(commit, root_tree).unwrap();
        }
        drop(roots);
        let whole = std::fs::read(&path).unwrap();
        assert_eq!(whole.len(), HEADER_LEN + 4 * ROOT_RECORD_LEN);
        let cut_path = dir.path().join("cut");
        for cut in 0..=whole.len() {
            std::fs::write(&cut_path, &whole[..cut]).unwrap();
            let opened = Roots::open(&cut_path);
            if cut < HEADER_LEN {
                // The header is synced at creation: a short file is
                // damage, not a new store.
                let error = opened.unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Corrupt, "cut at {cut}");
                continue;
            }
            let roots = opened.unwrap();
            let records = (cut - HEADER_LEN) / ROOT_RECORD_LEN;
            let torn = (cut - HEADER_LEN) % ROOT_RECORD_LEN;
            assert_eq!(roots.all(), marked[..records], "cut at {cut}");
            assert_eq!(roots.dropped_tail_bytes(), torn as u64, "cut at {cut}");
            // The torn tail is gone from the file, and an append lands
            // behind the last whole record.
            roots.mark_complete(&oid(50), &oid(150)).unwrap();
            drop(roots);
            let reopened = Roots::open(&cut_path).unwrap();
            assert_eq!(reopened.dropped_tail_bytes(), 0, "cut at {cut}");
            assert_eq!(reopened.all().len(), records + 1, "cut at {cut}");
            assert_eq!(reopened.root_of(&oid(50)), Some(oid(150)), "cut at {cut}");
        }
    }

    /// Damage at every byte: a flipped bit never yields a commit or a
    /// root that was not marked.
    #[test]
    fn a_flip_at_every_byte_never_invents_a_root() {
        let dir = scratch("flip");
        let path = dir.path().join("roots");
        let roots = Roots::open(&path).unwrap();
        let marked: Vec<(Oid, Oid)> = (1..=3u8).map(|n| (oid(n), oid(n + 100))).collect();
        for (commit, root_tree) in &marked {
            roots.mark_complete(commit, root_tree).unwrap();
        }
        drop(roots);
        let whole = std::fs::read(&path).unwrap();
        let flipped_path = dir.path().join("flipped");
        for at in 0..whole.len() {
            let mut damaged = whole.clone();
            damaged[at] ^= 0x40;
            std::fs::write(&flipped_path, &damaged).unwrap();
            match Roots::open(&flipped_path) {
                Err(error) => {
                    assert!(at < HEADER_LEN, "flip at {at}: {error}");
                    assert!(
                        matches!(error.kind(), ErrorKind::Corrupt | ErrorKind::Unsupported),
                        "flip at {at}: {error}"
                    );
                }
                Ok(roots) => {
                    assert!(at >= HEADER_LEN, "flip at {at}");
                    // The damaged record and all after it are dropped.
                    let intact = (at - HEADER_LEN) / ROOT_RECORD_LEN;
                    assert_eq!(roots.all(), marked[..intact], "flip at {at}");
                    assert_eq!(
                        roots.dropped_tail_bytes(),
                        ((marked.len() - intact) * ROOT_RECORD_LEN) as u64
                    );
                }
            }
        }
    }
}
