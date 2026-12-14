//! The seen set: every path a hook answer has reported for a worktree.
//!
//! The upper alone is not the dirty set: create, add, status, delete
//! leaves no trace in it (overlay-erofs summary). Rule 4 therefore
//! reports every path that was once reported and is no longer in the
//! upper. The set is never trimmed inside an epoch.
//!
//! ## File format: `wt/<id>/seen`
//!
//! The `hr_common::durable` header (magic `HRSEEN\0\0`, version 1,
//! header length 96), then:
//!
//! ```text
//! 32  epoch            u64le     random, issuable; names this incarnation
//! 40  boot_id          16 bytes  the boot the epoch belongs to
//! 56  worktree         16 bytes  the worktree id
//! 72  clock_offset     i64le     realtime minus boot clock, ns,
//!                                saturated, when the header was written
//! 80  attach           u64le     the volume attach instance the epoch
//!                                belongs to
//! 88  checksum         u64le     checksum64 of bytes 32..88
//! ```
//!
//! The clock offset is in the header because an answer that adds nothing
//! appends nothing: without it a set with no record would have no offset
//! to compare with after an agent restart, and a backward step of the
//! clock in between would go unseen.
//!
//! then records, appended, one per answer:
//!
//! ```text
//! 0   len              u32le     bytes of the body
//! 4   body:
//!       stamp          u64le     raw stamp of the answer's token
//!       clock_offset   i64le     realtime minus boot clock, ns, saturated
//!       path_count     u32le     paths added by this answer
//!       paths          path_count NUL-terminated paths
//! 4+len checksum       u64le     checksum64 of len and body
//! ```
//!
//! ## Rules
//!
//! - The record of an answer is appended with `write(2)` before the
//!   answer leaves the agent. It is not synced. What makes that safe is
//!   the epoch binding: unsynced appends are lost only with the page
//!   cache, and the page cache of a volume is lost at a power loss or
//!   reboot (the boot id differs) and when the volume is detached and
//!   attached again without one (the attach instance differs). Either
//!   ends the epoch, and every old token gets `/`. After an agent crash
//!   the page cache still holds the append and the epoch continues.
//! - An answer that adds no path and whose binding is the one already
//!   stored appends nothing: a clean status writes nothing.
//!   `EpochBinding::check` returns the stored binding unless the clock
//!   offset moved by more than the tolerance, so read jitter never
//!   appends.
//! - A reader that finds a torn or damaged record cannot know what was
//!   lost. It keeps the paths before it and starts a new incarnation: a
//!   new file with a new epoch, published by rename.
//! - A new incarnation is also started on a new boot id, on a new attach
//!   instance, on a backward clock step, by fork (a copy of the paths
//!   under a new epoch) and by compaction (empty).
//! - Creation writes the header only, without a sync.
//! - A record that could not be written whole poisons the open set:
//!   every later answer fails (the hook exits non-zero and git scans)
//!   until the file is opened again, which finds the torn record and
//!   starts a new incarnation.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use hr_common::durable::{self, Durability, DurableError, FileKind, checksum64};
use hr_common::{BootId, Epoch, WorktreeId};

use crate::TrackError;
use crate::answer::PathList;
use crate::judge::{CLOCK_STEP_TOLERANCE_NS, EpochBinding};

/// The file kind of a seen set.
pub const SEEN_FILE: FileKind = FileKind { magic: *b"HRSEEN\0\0", name: "seen set", version: 1 };

/// Length of a seen set's header.
pub const SEEN_HEADER_LEN: u32 = 96;

/// Every path a hook answer has reported, within one epoch.
pub trait SeenSet {
    /// The epoch of this incarnation.
    fn epoch(&self) -> Epoch;

    /// What the epoch is bound to: the boot id, the attach instance and
    /// the clock offset last stored.
    fn binding(&self) -> EpochBinding;

    /// Whether a path was ever reported.
    fn contains(&self, path: &[u8]) -> bool;

    /// Call `visit` with every path, in byte order.
    fn for_each(&self, visit: &mut dyn FnMut(&[u8]));

    /// Record one answer: add `paths` and store `binding` and the raw
    /// stamp. Writes nothing when `paths` adds no path and `binding` is
    /// the one already stored. Must be durable against an agent crash
    /// before it returns.
    fn record_answer(
        &mut self,
        paths: &PathList,
        stamp_raw: u64,
        binding: EpochBinding,
    ) -> Result<(), TrackError>;
}

/// A seen set in memory: the fake for the model and the property tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemSeen {
    epoch: Epoch,
    binding: EpochBinding,
    paths: BTreeSet<Vec<u8>>,
}

impl MemSeen {
    /// An empty set in a given epoch.
    #[must_use]
    pub fn new(epoch: Epoch, binding: EpochBinding) -> MemSeen {
        MemSeen { epoch, binding, paths: BTreeSet::new() }
    }

    /// Number of paths.
    #[must_use]
    pub fn len(&self) -> usize {
        self.paths.len()
    }

    /// Whether the set is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
}

impl SeenSet for MemSeen {
    fn epoch(&self) -> Epoch {
        self.epoch
    }

    fn binding(&self) -> EpochBinding {
        self.binding
    }

    fn contains(&self, path: &[u8]) -> bool {
        self.paths.contains(path)
    }

    fn for_each(&self, visit: &mut dyn FnMut(&[u8])) {
        for path in &self.paths {
            visit(path);
        }
    }

    fn record_answer(
        &mut self,
        paths: &PathList,
        _stamp_raw: u64,
        binding: EpochBinding,
    ) -> Result<(), TrackError> {
        for path in paths.iter() {
            self.paths.insert(path.to_vec());
        }
        self.binding = binding;
        Ok(())
    }
}

/// How a seen-set file was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    /// The file was intact and its epoch continues.
    Continued,
    /// A new incarnation was started, for this reason.
    NewIncarnation(NewIncarnation),
}

/// Why a new incarnation was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NewIncarnation {
    /// The file did not exist or had no valid header (a crash during
    /// creation).
    Absent,
    /// A record was torn or damaged.
    Damaged,
    /// The boot id changed.
    NewBoot,
    /// The volume attach instance changed.
    NewAttach,
    /// The realtime clock stepped backwards.
    ClockSteppedBack,
}

/// The durable seen set of one worktree. One writer: the agent.
#[derive(Debug)]
pub struct SeenFile {
    path: PathBuf,
    worktree: WorktreeId,
    mem: MemSeen,
    /// The file, open for appending.
    file: File,
    /// A record was not written whole: the file's tail is unknown.
    poisoned: bool,
}

/// Bytes of a record's body that are not paths: stamp, clock offset,
/// path count.
const RECORD_FIXED: usize = 20;

/// Offset of the path count in a record: after the length, the stamp and
/// the clock offset.
const RECORD_COUNT_AT: usize = 4 + 16;

/// Offset of the clock offset in a record: after the length and the
/// stamp.
const RECORD_OFFSET_AT: usize = 4 + 8;

/// The largest body of one record. A set with more path bytes than this
/// is written as several records.
const RECORD_BODY_MAX: usize = 1 << 28;

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> TrackError {
    let path = path.to_path_buf();
    move |source| TrackError::Seen(DurableError::Io { op, path, source })
}

/// The clock offset as the file stores it.
fn stored_offset(binding: &EpochBinding) -> i64 {
    i64::try_from(binding.clock_offset_ns).unwrap_or(if binding.clock_offset_ns < 0 {
        i64::MIN
    } else {
        i64::MAX
    })
}

/// The header of an incarnation.
fn header_bytes(worktree: WorktreeId, epoch: Epoch, binding: &EpochBinding) -> Vec<u8> {
    let mut out = Vec::with_capacity(SEEN_HEADER_LEN as usize);
    out.extend_from_slice(&SEEN_FILE.header(SEEN_HEADER_LEN));
    out.extend_from_slice(&epoch.0.to_le_bytes());
    out.extend_from_slice(&binding.boot_id.0);
    out.extend_from_slice(worktree.as_bytes());
    out.extend_from_slice(&stored_offset(binding).to_le_bytes());
    out.extend_from_slice(&binding.attach.to_le_bytes());
    let sum = checksum64(&out[durable::HEADER_LEN..]);
    out.extend_from_slice(&sum.to_le_bytes());
    out
}

/// Append the records of one answer to `out`: one record, or several
/// when the paths do not fit a body of `body_max` bytes.
fn record_bytes<'a>(
    out: &mut Vec<u8>,
    stamp_raw: u64,
    binding: &EpochBinding,
    paths: impl IntoIterator<Item = &'a [u8]>,
    body_max: usize,
) {
    let mut paths = paths.into_iter().peekable();
    loop {
        let start = out.len();
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&stamp_raw.to_le_bytes());
        out.extend_from_slice(&stored_offset(binding).to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        let mut count = 0u32;
        while let Some(path) = paths.peek() {
            let body = out.len() - start - 4;
            if count != 0 && (count == u32::MAX || body + path.len() + 1 > body_max) {
                break;
            }
            out.extend_from_slice(path);
            out.push(0);
            count += 1;
            paths.next();
        }
        // A body is at most one path over the limit, and a path is at
        // most a few kilobytes.
        let body = u32::try_from(out.len() - start - 4).unwrap_or(u32::MAX);
        out[start..start + 4].copy_from_slice(&body.to_le_bytes());
        let count_at = start + RECORD_COUNT_AT;
        out[count_at..count_at + 4].copy_from_slice(&count.to_le_bytes());
        let sum = checksum64(&out[start..]);
        out.extend_from_slice(&sum.to_le_bytes());
        if paths.peek().is_none() {
            return;
        }
    }
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// What the fixed part of a file says.
struct Header {
    epoch: Epoch,
    boot_id: BootId,
    worktree: WorktreeId,
    clock_offset: i64,
    attach: u64,
}

/// Parse the header. `Ok(None)` when there is no valid header of this
/// version; `Err` for a header of another version, which is refused.
fn parse_header(bytes: &[u8]) -> Result<Option<Header>, DurableError> {
    let length = SEEN_HEADER_LEN as usize;
    match SEEN_FILE.check(bytes) {
        Ok(found) if found == length => {}
        Ok(_) | Err(DurableError::Magic { .. } | DurableError::Damaged { .. }) => return Ok(None),
        Err(error) => return Err(error),
    }
    let fields = &bytes[durable::HEADER_LEN..length - 8];
    if u64_at(bytes, length - 8) != Some(checksum64(fields)) {
        return Ok(None);
    }
    let array = |at: usize| -> Option<[u8; 16]> { fields.get(at..at + 16)?.try_into().ok() };
    let header = (|| {
        Some(Header {
            epoch: Epoch(u64_at(fields, 0)?),
            boot_id: BootId(array(8)?),
            worktree: WorktreeId::from_bytes(array(24)?),
            clock_offset: i64::from_le_bytes(u64_at(fields, 40)?.to_le_bytes()),
            attach: u64_at(fields, 48)?,
        })
    })();
    Ok(header)
}

/// Parse the record at the start of `bytes`: its length in the file and
/// its clock offset, with its paths added to `paths`. `None` when the
/// record is torn or damaged; `paths` is then unchanged.
fn parse_record(bytes: &[u8], paths: &mut BTreeSet<Vec<u8>>) -> Option<(usize, i64)> {
    let body_len = u32_at(bytes, 0)? as usize;
    let end = 4usize.checked_add(body_len)?;
    let record = bytes.get(..end)?;
    if u64_at(bytes, end)? != checksum64(record) || body_len < RECORD_FIXED {
        return None;
    }
    let clock_offset = i64::from_le_bytes(u64_at(record, RECORD_OFFSET_AT)?.to_le_bytes());
    let count = u32_at(record, RECORD_COUNT_AT)? as usize;
    let listed = record.get(RECORD_COUNT_AT + 4..)?;
    if !listed.is_empty() && listed.last() != Some(&0) {
        return None;
    }
    let found: Vec<&[u8]> = match listed.split_last() {
        Some((_, all)) => all.split(|byte| *byte == 0).collect(),
        None => Vec::new(),
    };
    if found.len() != count || found.iter().any(|path| path.is_empty()) {
        return None;
    }
    paths.extend(found.into_iter().map(<[u8]>::to_vec));
    Some((end + 8, clock_offset))
}

impl SeenFile {
    /// Create the seen set of a new worktree: the header only, no sync.
    /// `epoch` is fresh and issuable.
    pub fn create(
        path: &Path,
        worktree: WorktreeId,
        epoch: Epoch,
        binding: EpochBinding,
    ) -> Result<SeenFile, TrackError> {
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .map_err(io_error("create", path))?;
        // An earlier file of this name is replaced: creation owns it.
        file.set_len(0).map_err(io_error("truncate", path))?;
        let mut seen = SeenFile {
            path: path.to_path_buf(),
            worktree,
            mem: MemSeen::new(epoch, binding),
            file,
            poisoned: false,
        };
        seen.append(&header_bytes(worktree, epoch, &binding))?;
        Ok(seen)
    }

    /// Open the seen set of an existing worktree, ending its epoch when
    /// the rules above say so. `fresh_epoch` is used for a new
    /// incarnation.
    ///
    /// A new incarnation keeps every path that could be read: a path
    /// too many is reported once more, a path too few is an edit git
    /// never sees. A file of another format version is refused.
    pub fn open(
        path: &Path,
        worktree: WorktreeId,
        now: EpochBinding,
        fresh_epoch: Epoch,
    ) -> Result<(SeenFile, Opened), TrackError> {
        let restart = |paths: BTreeSet<Vec<u8>>, reason: NewIncarnation| {
            SeenFile::publish(path, worktree, fresh_epoch, now, paths)
                .map(|seen| (seen, Opened::NewIncarnation(reason)))
        };
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return restart(BTreeSet::new(), NewIncarnation::Absent);
            }
            Err(error) => return Err(io_error("read", path)(error)),
        };
        let Some(header) = parse_header(&bytes)? else {
            return restart(BTreeSet::new(), NewIncarnation::Absent);
        };

        let mut paths = BTreeSet::new();
        let mut clock_offset = header.clock_offset;
        let mut at = SEEN_HEADER_LEN as usize;
        let mut damaged = header.worktree != worktree;
        while at < bytes.len() {
            let Some((length, offset)) = parse_record(&bytes[at..], &mut paths) else {
                damaged = true;
                break;
            };
            at += length;
            clock_offset = offset;
        }

        let stored = EpochBinding {
            boot_id: header.boot_id,
            attach: header.attach,
            clock_offset_ns: i128::from(clock_offset),
        };
        let tolerance = i128::from(CLOCK_STEP_TOLERANCE_NS);
        let reason = if damaged {
            Some(NewIncarnation::Damaged)
        } else if stored.boot_id != now.boot_id {
            Some(NewIncarnation::NewBoot)
        } else if stored.attach != now.attach {
            Some(NewIncarnation::NewAttach)
        } else if now.clock_offset_ns < stored.clock_offset_ns - tolerance {
            Some(NewIncarnation::ClockSteppedBack)
        } else {
            None
        };
        if let Some(reason) = reason {
            return restart(paths, reason);
        }
        let file = OpenOptions::new().append(true).open(path).map_err(io_error("open", path))?;
        let mem = MemSeen { epoch: header.epoch, binding: stored, paths };
        let seen = SeenFile { path: path.to_path_buf(), worktree, mem, file, poisoned: false };
        Ok((seen, Opened::Continued))
    }

    /// Write a copy of this set's paths as a new incarnation for another
    /// worktree: the seen set of a fork.
    pub fn fork_to(
        &self,
        path: &Path,
        worktree: WorktreeId,
        epoch: Epoch,
        binding: EpochBinding,
    ) -> Result<SeenFile, TrackError> {
        SeenFile::publish(path, worktree, epoch, binding, self.mem.paths.clone())
    }

    /// Publish a new incarnation with `paths` by rename, without a sync.
    fn publish(
        path: &Path,
        worktree: WorktreeId,
        epoch: Epoch,
        binding: EpochBinding,
        paths: BTreeSet<Vec<u8>>,
    ) -> Result<SeenFile, TrackError> {
        let mut bytes = header_bytes(worktree, epoch, &binding);
        if !paths.is_empty() {
            let listed = paths.iter().map(Vec::as_slice);
            record_bytes(&mut bytes, 0, &binding, listed, RECORD_BODY_MAX);
        }
        durable::write_atomic(path, &bytes, Durability::None)?;
        let file = OpenOptions::new().append(true).open(path).map_err(io_error("open", path))?;
        let mem = MemSeen { epoch, binding, paths };
        Ok(SeenFile { path: path.to_path_buf(), worktree, mem, file, poisoned: false })
    }

    /// Append `bytes` with one `write`. A failure poisons the set.
    fn append(&mut self, bytes: &[u8]) -> Result<(), TrackError> {
        if let Err(error) = self.file.write_all(bytes) {
            self.poisoned = true;
            return Err(io_error("append to", &self.path)(error));
        }
        Ok(())
    }

    /// The file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The worktree it belongs to.
    #[must_use]
    pub fn worktree(&self) -> WorktreeId {
        self.worktree
    }
}

impl SeenSet for SeenFile {
    fn epoch(&self) -> Epoch {
        self.mem.epoch()
    }

    fn binding(&self) -> EpochBinding {
        self.mem.binding()
    }

    fn contains(&self, path: &[u8]) -> bool {
        self.mem.contains(path)
    }

    fn for_each(&self, visit: &mut dyn FnMut(&[u8])) {
        self.mem.for_each(visit);
    }

    fn record_answer(
        &mut self,
        paths: &PathList,
        stamp_raw: u64,
        binding: EpochBinding,
    ) -> Result<(), TrackError> {
        let damaged = |what| TrackError::Seen(DurableError::Damaged { kind: SEEN_FILE.name, what });
        if self.poisoned {
            return Err(damaged("an earlier record was not written whole"));
        }
        let stored = self.mem.binding;
        if binding.boot_id != stored.boot_id || binding.attach != stored.attach {
            // The epoch ended: its seen set takes no more answers.
            return Err(damaged("the answer belongs to another boot or attach instance"));
        }
        let added: BTreeSet<&[u8]> =
            paths.iter().filter(|path| !self.mem.paths.contains(*path)).collect();
        if added.is_empty() && binding == stored {
            return Ok(());
        }
        let mut record = Vec::new();
        record_bytes(&mut record, stamp_raw, &binding, added.iter().copied(), RECORD_BODY_MAX);
        self.append(&record)?;
        self.mem.paths.extend(added.into_iter().map(<[u8]>::to_vec));
        self.mem.binding = binding;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use hr_common::error::{Classify, ErrorKind};
    use hr_testkit::TempDir;

    use super::*;

    fn binding() -> EpochBinding {
        EpochBinding { boot_id: BootId([1; 16]), attach: 7, clock_offset_ns: 1_000_000_000 }
    }

    fn id(text: &str) -> WorktreeId {
        text.parse().unwrap()
    }

    fn worktree() -> WorktreeId {
        id("01ARZ3NDEKTSV4RRFFQ69G5FAV")
    }

    fn list(paths: &[&[u8]]) -> PathList {
        let mut out = PathList::new();
        for path in paths {
            out.push_path(path);
        }
        out
    }

    fn paths_of(seen: &dyn SeenSet) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        seen.for_each(&mut |path| out.push(path.to_vec()));
        out
    }

    /// A set with three answers, and the file length after the header
    /// and after each answer.
    fn three_answers(path: &Path) -> (SeenFile, Vec<u64>) {
        let mut seen = SeenFile::create(path, worktree(), Epoch(11), binding()).unwrap();
        let mut ends = vec![std::fs::metadata(path).unwrap().len()];
        for (stamp, paths) in [
            (100, list(&[b"a/one", b"b"])),
            (200, list(&[b"a/two"])),
            (300, list(&[b"c/d/three", b"a/one", b"z"])),
        ] {
            seen.record_answer(&paths, stamp, binding()).unwrap();
            ends.push(std::fs::metadata(path).unwrap().len());
        }
        (seen, ends)
    }

    #[test]
    fn the_memory_set_only_grows() {
        let mut seen = MemSeen::new(Epoch(3), binding());
        seen.record_answer(&list(&[b"b", b"a/c"]), 0, binding()).unwrap();
        seen.record_answer(&PathList::new(), 0, binding()).unwrap();
        assert!(seen.contains(b"a/c") && seen.contains(b"b") && !seen.contains(b"a"));
        assert_eq!(paths_of(&seen), [b"a/c".to_vec(), b"b".to_vec()]);
        assert_eq!((seen.len(), seen.epoch()), (2, Epoch(3)));
    }

    #[test]
    fn creation_writes_the_header_only_and_the_epoch_continues() {
        let dir = TempDir::new("hr-track-seen").unwrap();
        let path = dir.path().join("seen");
        std::fs::write(&path, b"left over from an earlier worktree at this path").unwrap();
        let seen = SeenFile::create(&path, worktree(), Epoch(11), binding()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), u64::from(SEEN_HEADER_LEN));
        assert_eq!(
            (seen.epoch(), seen.binding(), seen.worktree()),
            (Epoch(11), binding(), worktree())
        );
        assert_eq!(seen.path(), path);
        drop(seen);

        // An agent restart: same boot, same attach, the clock a little on.
        let now = EpochBinding { clock_offset_ns: binding().clock_offset_ns + 900, ..binding() };
        let (seen, opened) = SeenFile::open(&path, worktree(), now, Epoch(12)).unwrap();
        assert_eq!(opened, Opened::Continued);
        // The stored binding is kept: only a move beyond the tolerance is
        // stored, and that is the caller's decision at the next answer.
        assert_eq!((seen.epoch(), seen.binding()), (Epoch(11), binding()));
        assert!(paths_of(&seen).is_empty());
    }

    #[test]
    fn an_answer_that_adds_nothing_appends_nothing() {
        let dir = TempDir::new("hr-track-seen").unwrap();
        let path = dir.path().join("seen");
        let (mut seen, ends) = three_answers(&path);
        assert!(ends.windows(2).all(|pair| pair[0] < pair[1]), "{ends:?}");
        let before = std::fs::read(&path).unwrap();

        // No path, the same paths again, and duplicates of known paths.
        seen.record_answer(&PathList::new(), 400, binding()).unwrap();
        seen.record_answer(&list(&[b"a/one", b"z", b"z"]), 500, binding()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // A binding that moved is stored, with no path.
        let moved = EpochBinding { clock_offset_ns: 2_000_000_000, ..binding() };
        seen.record_answer(&PathList::new(), 600, moved).unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), before.len() + 4 + RECORD_FIXED + 8);
        seen.record_answer(&PathList::new(), 700, moved).unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), before.len() + 4 + RECORD_FIXED + 8);
        drop(seen);

        let (seen, opened) = SeenFile::open(&path, worktree(), moved, Epoch(12)).unwrap();
        assert_eq!(opened, Opened::Continued);
        assert_eq!(seen.binding(), moved);
        assert_eq!(
            paths_of(&seen),
            [&b"a/one"[..], b"a/two", b"b", b"c/d/three", b"z"].map(<[u8]>::to_vec)
        );
    }

    #[test]
    fn a_cut_at_every_byte_keeps_whole_records_and_ends_the_epoch_when_one_is_torn() {
        let dir = TempDir::new("hr-track-seen").unwrap();
        let whole = dir.path().join("whole");
        let (seen, ends) = three_answers(&whole);
        drop(seen);
        let bytes = std::fs::read(&whole).unwrap();
        let per_record: [&[&[u8]]; 4] = [
            &[],
            &[b"a/one", b"b"],
            &[b"a/one", b"a/two", b"b"],
            &[b"a/one", b"a/two", b"b", b"c/d/three", b"z"],
        ];

        let cut = dir.path().join("cut");
        for length in 0..=bytes.len() {
            std::fs::write(&cut, &bytes[..length]).unwrap();
            let (seen, opened) = SeenFile::open(&cut, worktree(), binding(), Epoch(12)).unwrap();
            let length = length as u64;
            let whole_records = ends.iter().rposition(|end| *end <= length);
            let expected = match whole_records {
                None => Opened::NewIncarnation(NewIncarnation::Absent),
                Some(records) if ends[records] == length => Opened::Continued,
                Some(_) => Opened::NewIncarnation(NewIncarnation::Damaged),
            };
            assert_eq!(opened, expected, "cut at {length}");
            let epoch = if opened == Opened::Continued { Epoch(11) } else { Epoch(12) };
            assert_eq!(seen.epoch(), epoch, "cut at {length}");
            // Every path of a whole record is kept, and nothing else.
            let kept: Vec<Vec<u8>> =
                per_record[whole_records.unwrap_or(0)].iter().map(|p| p.to_vec()).collect();
            assert_eq!(paths_of(&seen), kept, "cut at {length}");
            drop(seen);

            // What open left is a whole file again: the new incarnation
            // was published by rename and continues.
            let (again, reopened) = SeenFile::open(&cut, worktree(), binding(), Epoch(13)).unwrap();
            assert_eq!(reopened, Opened::Continued, "cut at {length}");
            assert_eq!(paths_of(&again), kept, "cut at {length}");
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                2,
                "a temporary file is left"
            );
        }
    }

    #[test]
    fn a_flipped_bit_anywhere_never_continues_the_epoch_with_fewer_paths() {
        let dir = TempDir::new("hr-track-seen").unwrap();
        let whole = dir.path().join("whole");
        let (seen, _) = three_answers(&whole);
        let all = paths_of(&seen);
        drop(seen);
        let bytes = std::fs::read(&whole).unwrap();
        let damaged = dir.path().join("damaged");
        for at in 0..bytes.len() {
            let mut copy = bytes.clone();
            copy[at] ^= 0x10;
            std::fs::write(&damaged, &copy).unwrap();
            match SeenFile::open(&damaged, worktree(), binding(), Epoch(12)) {
                Ok((seen, Opened::Continued)) => {
                    panic!(
                        "byte {at}: continued epoch {:?} with {:?}",
                        seen.epoch(),
                        paths_of(&seen)
                    )
                }
                Ok((seen, Opened::NewIncarnation(_))) => {
                    assert_eq!(seen.epoch(), Epoch(12), "byte {at}");
                    assert!(paths_of(&seen).iter().all(|path| all.contains(path)), "byte {at}");
                }
                Err(error) => panic!("byte {at}: {error}"),
            }
        }
    }

    #[test]
    fn a_file_of_another_format_version_is_refused_not_guessed() {
        let dir = TempDir::new("hr-track-seen").unwrap();
        let path = dir.path().join("seen");
        drop(three_answers(&path));
        let mut bytes = std::fs::read(&path).unwrap();
        let newer = FileKind { version: SEEN_FILE.version + 1, ..SEEN_FILE };
        bytes[..durable::HEADER_LEN].copy_from_slice(&newer.header(SEEN_HEADER_LEN));
        std::fs::write(&path, &bytes).unwrap();
        let error = SeenFile::open(&path, worktree(), binding(), Epoch(12)).unwrap_err();
        assert_eq!((error.kind(), error.code()), (ErrorKind::Unsupported, "track.seen"));
        // The file is left as it was.
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn a_new_boot_a_new_attach_and_a_backward_step_start_a_new_incarnation() {
        let dir = TempDir::new("hr-track-seen").unwrap();
        let path = dir.path().join("seen");
        let other_boot = EpochBinding { boot_id: BootId([2; 16]), ..binding() };
        let other_attach = EpochBinding { attach: 8, ..binding() };
        let stepped_back = EpochBinding {
            clock_offset_ns: binding().clock_offset_ns - i128::from(CLOCK_STEP_TOLERANCE_NS) - 1,
            ..binding()
        };
        let within = EpochBinding {
            clock_offset_ns: binding().clock_offset_ns - i128::from(CLOCK_STEP_TOLERANCE_NS),
            ..binding()
        };
        let forward = EpochBinding { clock_offset_ns: 9_000_000_000, ..binding() };
        for (now, expected) in [
            (other_boot, Opened::NewIncarnation(NewIncarnation::NewBoot)),
            (other_attach, Opened::NewIncarnation(NewIncarnation::NewAttach)),
            (stepped_back, Opened::NewIncarnation(NewIncarnation::ClockSteppedBack)),
            (within, Opened::Continued),
            (forward, Opened::Continued),
        ] {
            drop(three_answers(&path));
            let (seen, opened) = SeenFile::open(&path, worktree(), now, Epoch(12)).unwrap();
            assert_eq!(opened, expected);
            // The paths are kept either way: a superset is safe.
            assert_eq!(paths_of(&seen).len(), 5);
            if opened == Opened::Continued {
                assert_eq!((seen.epoch(), seen.binding()), (Epoch(11), binding()));
            } else {
                assert_eq!((seen.epoch(), seen.binding()), (Epoch(12), now));
            }
        }

        // The offset of the last record counts, not the header's: after a
        // stored forward move, a fall back to the first offset is a step.
        let (mut seen, _) = three_answers(&path);
        seen.record_answer(&PathList::new(), 400, forward).unwrap();
        drop(seen);
        let (_, opened) = SeenFile::open(&path, worktree(), binding(), Epoch(12)).unwrap();
        assert_eq!(opened, Opened::NewIncarnation(NewIncarnation::ClockSteppedBack));

        // A file of another worktree is not this worktree's epoch.
        drop(three_answers(&path));
        let other = id("01BX5ZZKBKACTAV9WEVGEMMVRZ");
        let (seen, opened) = SeenFile::open(&path, other, binding(), Epoch(12)).unwrap();
        assert_eq!(opened, Opened::NewIncarnation(NewIncarnation::Damaged));
        assert_eq!((seen.epoch(), seen.worktree()), (Epoch(12), other));

        // No file at all.
        std::fs::remove_file(&path).unwrap();
        let (seen, opened) = SeenFile::open(&path, worktree(), binding(), Epoch(12)).unwrap();
        assert_eq!(opened, Opened::NewIncarnation(NewIncarnation::Absent));
        assert!(paths_of(&seen).is_empty() && path.exists());
    }

    #[test]
    fn an_answer_of_another_boot_or_attach_is_refused_and_nothing_is_written() {
        let dir = TempDir::new("hr-track-seen").unwrap();
        let path = dir.path().join("seen");
        let (mut seen, _) = three_answers(&path);
        let before = std::fs::read(&path).unwrap();
        for binding in [
            EpochBinding { boot_id: BootId([2; 16]), ..binding() },
            EpochBinding { attach: 8, ..binding() },
        ] {
            let error = seen.record_answer(&list(&[b"new"]), 400, binding).unwrap_err();
            assert_eq!((error.kind(), error.code()), (ErrorKind::Corrupt, "track.seen"));
        }
        assert!(!seen.contains(b"new"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_fork_gets_the_paths_under_its_own_epoch() {
        let dir = TempDir::new("hr-track-seen").unwrap();
        let (source, _) = three_answers(&dir.path().join("seen"));
        let fork = id("01BX5ZZKBKACTAV9WEVGEMMVRZ");
        let target = dir.path().join("fork-seen");
        let mut copy = source.fork_to(&target, fork, Epoch(77), binding()).unwrap();
        assert_eq!((copy.epoch(), copy.worktree()), (Epoch(77), fork));
        assert_eq!(paths_of(&copy), paths_of(&source));
        copy.record_answer(&list(&[b"only/in/the/fork"]), 900, binding()).unwrap();
        assert!(!source.contains(b"only/in/the/fork"));
        drop(copy);
        let (copy, opened) = SeenFile::open(&target, fork, binding(), Epoch(78)).unwrap();
        assert_eq!((opened, copy.epoch()), (Opened::Continued, Epoch(77)));
        assert_eq!(paths_of(&copy).len(), 6);
    }

    #[test]
    fn many_paths_split_into_records_that_read_back() {
        let binding = binding();
        let paths: Vec<Vec<u8>> =
            (0..50u32).map(|n| format!("dir/file-{n:02}").into_bytes()).collect();
        // Bodies of at most 64 bytes: the fixed 20 and three paths of 12.
        let mut bytes = Vec::new();
        record_bytes(&mut bytes, 5, &binding, paths.iter().map(Vec::as_slice), 64);
        let mut read = BTreeSet::new();
        let (mut at, mut records) = (0, 0);
        while at < bytes.len() {
            let (length, offset) = parse_record(&bytes[at..], &mut read).unwrap();
            assert!(length <= 4 + 64 + 8 && offset == 1_000_000_000);
            at += length;
            records += 1;
        }
        assert_eq!(records, 17);
        assert_eq!(read.into_iter().collect::<Vec<_>>(), paths);
        // A path longer than a body still gets its record.
        let long = vec![b'x'; 200];
        let mut bytes = Vec::new();
        record_bytes(&mut bytes, 5, &binding, [long.as_slice(), b"y"], 64);
        let mut read = BTreeSet::new();
        let (length, _) = parse_record(&bytes, &mut read).unwrap();
        assert_eq!(read.len(), 1);
        parse_record(&bytes[length..], &mut read).unwrap();
        assert_eq!(read.len(), 2);
        // No path at all is one record with none.
        let mut bytes = Vec::new();
        record_bytes(&mut bytes, 5, &binding, [], RECORD_BODY_MAX);
        assert_eq!(bytes.len(), 4 + RECORD_FIXED + 8);
        assert_eq!(parse_record(&bytes, &mut read), Some((bytes.len(), 1_000_000_000)));

        // An offset the file cannot hold is stored saturated.
        let far = EpochBinding { clock_offset_ns: i128::MAX, ..binding };
        assert_eq!(stored_offset(&far), i64::MAX);
        let far = EpochBinding { clock_offset_ns: i128::MIN, ..binding };
        assert_eq!(stored_offset(&far), i64::MIN);
    }
}
