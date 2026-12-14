//! The stat contract: what `lstat` reports for an unmodified path, and
//! what the index records for it.
//!
//! Stock git decides whether a file changed by comparing `lstat` with the
//! stat data in its index. If one field differs, git reads and hashes the
//! file. On a lazy mount that turns a status into a download of the whole
//! tree. The mount and the index writer therefore both take every field
//! from this module, and cannot disagree.
//!
//! What git 2.53 compares, by default (`match_stat_data` in `statinfo.c`,
//! `ce_match_stat_basic` in `read-cache.c`, and measured in
//! `spikes/git-index-contract`): mtime seconds, ctime seconds, the low 32
//! bits of the inode number, uid, gid, the size truncated to 32 bits, the
//! file type and the owner-execute bit. Not compared: nanoseconds (unless
//! git is built with `USE_NSEC`; the contract reports zero so that such a
//! build agrees too), `st_dev` (unless built with `USE_STDEV`) and
//! `st_nlink`.
//!
//! The contract covers a path that is absent from a worktree's upper
//! layer. A path the agent has written reports what the volume reports.

use crate::entry::TreeEntryRef;
use crate::id::{Oid, Sha256};
use crate::ino::{InoClass, PathHash};
use crate::mode::{EntryKind, Mode};

/// Version of the contract in this module and in [`crate::ino`]. Stores
/// and index templates record it. Any change to a value an existing mount
/// or index could hold (an inode construction, a time, a mode) must bump
/// it; the golden-value tests fail when that happens by accident.
///
/// One change was made without a bump, in review round 2: the time of a
/// file whose LFS pointer the mount resolves is that of the LFS object,
/// where it was that of the pointer blob. The crate README says why
/// ("Differences from the architecture document", item 5) and what a
/// bump would break outside this crate.
pub const STAT_CONTRACT_VERSION: u32 = 1;

/// First second of the clean-file time window: 2001-09-09T01:46:40Z, the
/// `T0` of the architecture document.
///
/// Chosen to be far in the past, after 1980 (zip archives cannot store
/// earlier times), positive and small enough for every 32-bit field, and
/// recognisable: clean times are the ten-digit numbers 1000000000 to
/// 1033554431.
pub const CLEAN_MTIME_BASE: i64 = 1_000_000_000;

/// Length of the clean-file time window in seconds: 2^25, about 388 days.
pub const CLEAN_MTIME_WINDOW: i64 = 1 << 25;

/// Last second of the clean-file time window: 2002-10-02T10:27:11Z.
///
/// An index file that vouches for clean entries must have an mtime at
/// least one second later than this (see [`clean_mtime`]).
pub const CLEAN_MTIME_LAST: i64 = CLEAN_MTIME_BASE + CLEAN_MTIME_WINDOW - 1;

/// Nanoseconds of every clean timestamp.
pub const CLEAN_NSEC: u32 = 0;

/// Link count of every file and symlink in a snapshot. Inside one
/// snapshot every path has its own inode, so this is the truth.
pub const FILE_NLINK: u32 = 1;

/// Link count of every directory in a snapshot (architecture document,
/// section 5.2). Git does not compare it.
pub const DIR_NLINK: u32 = 2;

/// The `st_dev` value an index writer stores. Git records `st_dev` but
/// does not compare it (the check is inside `#ifdef USE_STDEV`), and the
/// real device number differs per mount, so the contract fixes zero.
pub const INDEX_DEV: u32 = 0;

/// The mtime, and the ctime, of an unmodified file, symlink or directory
/// whose content is the git object `oid`.
///
/// The value is [`CLEAN_MTIME_BASE`] plus the last four bytes of `oid`
/// (big-endian) modulo [`CLEAN_MTIME_WINDOW`]. Pass the id of the content:
/// the blob for a file or symlink, the tree for a directory, the commit
/// for a gitlink. A file whose LFS pointer the mount resolves has the LFS
/// object as its content, not the pointer blob: its time is the same
/// function of the object's SHA-256. [`TreeEntryRef::clean_mtime`] picks
/// the right one for an entry, and the mount and the index writer get
/// their times through it ([`StatFields::for_entry`],
/// [`IndexStat::for_entry`]).
///
/// Why a function of the content:
///
/// - one git object has one time on every machine and in every snapshot,
///   so one index serves every worktree of a commit, and a file that did
///   not change between two commits keeps its time;
/// - two different contents at one path almost never share (size, mtime):
///   the times agree with probability 2^-25, about 3e-8. Tools that cache
///   on path, size and mtime therefore see a change when a path holds
///   other content in another snapshot. A single constant time for all
///   files would hide every same-size change from them.
///
/// Why far in the past: git treats an index entry as possibly modified
/// ("racy") when its mtime second is not strictly older than the mtime
/// second of the index file itself (`is_racy_stat` in `read-cache.c`:
/// `istate->timestamp.sec <= sd->sd_mtime.sec`), and then reads the file.
/// Every clean time is at most [`CLEAN_MTIME_LAST`], decades before any
/// index file is written, so no clean entry is ever racy.
///
/// Times are whole seconds. Nanoseconds are [`CLEAN_NSEC`].
#[must_use]
pub const fn clean_mtime(oid: &Oid) -> i64 {
    let b = oid.as_bytes();
    clean_time_of_tail([b[16], b[17], b[18], b[19]])
}

/// [`clean_mtime`] for content that is an LFS object: the same function
/// of the last four bytes of its SHA-256. Reached through
/// [`TreeEntryRef::clean_mtime`].
pub(crate) const fn clean_mtime_of_lfs(sha256: &Sha256) -> i64 {
    let b = sha256.as_bytes();
    clean_time_of_tail([b[28], b[29], b[30], b[31]])
}

/// The one construction of a clean time, from the last four bytes of a
/// content id.
const fn clean_time_of_tail(tail: [u8; 4]) -> i64 {
    let tail = u32::from_be_bytes(tail);
    // Lossless widening; `i64::from` is not callable in a const fn.
    CLEAN_MTIME_BASE + (tail as i64 & (CLEAN_MTIME_WINDOW - 1))
}

/// The owner every path of a mount reports: the owner of the worktrees it
/// serves, not the user the daemon runs as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Owner {
    /// `st_uid`.
    pub uid: u32,
    /// `st_gid`.
    pub gid: u32,
}

/// Why an inode number cannot be used for an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StatError {
    /// A file or symlink was given a number that is neither in the file
    /// range nor a replacement.
    #[error("inode number {ino:#x} is not a file inode number")]
    NotAFileIno {
        /// The rejected number.
        ino: u64,
    },
    /// A directory was given a number that is neither in the directory
    /// range nor a replacement.
    #[error("inode number {ino:#x} is not a directory inode number")]
    NotADirIno {
        /// The rejected number.
        ino: u64,
    },
}

/// The `lstat` fields the contract fixes for an unmodified path.
///
/// Not included, because they are constants or not part of the contract:
/// nanoseconds ([`CLEAN_NSEC`]), link counts ([`FILE_NLINK`],
/// [`DIR_NLINK`]), `st_dev`, `st_blocks` and atime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StatFields {
    /// `st_ino`.
    pub ino: u64,
    /// `st_mode`, type and permission bits: `0100644`, `0100755`,
    /// `0120777` or `040755` (see [`Mode::lstat_mode`]).
    pub mode: u32,
    /// `st_size`.
    pub size: u64,
    /// `st_mtime` in whole seconds.
    pub mtime_sec: i64,
    /// `st_ctime` in whole seconds. Always equal to `mtime_sec`.
    pub ctime_sec: i64,
    /// `st_uid`.
    pub uid: u32,
    /// `st_gid`.
    pub gid: u32,
}

impl StatFields {
    /// The fields of `entry` under inode number `ino`. This is the one
    /// function a mount calls to answer `lstat` for an unmodified path.
    /// It hashes nothing and does not allocate.
    ///
    /// `ino` is what the mount's node table issued for
    /// [`TreeEntryRef::ino_key`]: the natural number, or a replacement.
    /// Its range must fit the entry, so that a
    /// wiring mistake is an error and not a silent mismatch: a file or
    /// symlink needs a file number, a tree or gitlink a directory number,
    /// and either may have a replacement.
    pub fn for_entry(
        entry: &TreeEntryRef<'_>,
        ino: u64,
        owner: Owner,
    ) -> Result<StatFields, StatError> {
        let class = InoClass::of(ino);
        match entry.kind() {
            EntryKind::File | EntryKind::Symlink => {
                if !matches!(class, Some(InoClass::File | InoClass::Replacement)) {
                    return Err(StatError::NotAFileIno { ino });
                }
            }
            EntryKind::Tree | EntryKind::Gitlink => {
                if !matches!(class, Some(InoClass::Dir | InoClass::Replacement)) {
                    return Err(StatError::NotADirIno { ino });
                }
            }
        }
        Ok(StatFields::assemble(entry.mode(), entry.clean_mtime(), entry.size(), ino, owner))
    }

    /// The fields of a file or symlink entry of the directory whose path
    /// hash is `dir`, under its natural inode number. `None` for a tree or
    /// gitlink. The index writer's path: see [`IndexStat::for_entry`].
    fn for_file(entry: &TreeEntryRef<'_>, dir: &PathHash, owner: Owner) -> Option<StatFields> {
        let ino = entry.file_ino(owner, dir)?;
        Some(StatFields::assemble(entry.mode(), entry.clean_mtime(), entry.size(), ino, owner))
    }

    /// The fields of a directory that has no tree entry of its own: the
    /// root of a snapshot. `tree` is the root tree; `ino` is what the
    /// mount's node table issued for the key
    /// `InoKey::Dir { owner, commit, path: PathHash::ROOT }`.
    pub fn for_root_tree(tree: &Oid, ino: u64, owner: Owner) -> Result<StatFields, StatError> {
        if !matches!(InoClass::of(ino), Some(InoClass::Dir | InoClass::Replacement)) {
            return Err(StatError::NotADirIno { ino });
        }
        Ok(StatFields::assemble(Mode::Tree, clean_mtime(tree), 0, ino, owner))
    }

    fn assemble(mode: Mode, time: i64, size: u64, ino: u64, owner: Owner) -> StatFields {
        StatFields {
            ino,
            mode: mode.lstat_mode(),
            size,
            mtime_sec: time,
            ctime_sec: time,
            uid: owner.uid,
            gid: owner.gid,
        }
    }

    /// The stat data git would record in its index after `lstat` returned
    /// these fields.
    #[must_use]
    pub fn index_stat(&self) -> IndexStat {
        IndexStat {
            ctime_sec: index_time(self.ctime_sec),
            ctime_nsec: CLEAN_NSEC,
            mtime_sec: index_time(self.mtime_sec),
            mtime_nsec: CLEAN_NSEC,
            dev: INDEX_DEV,
            ino: index_ino(self.ino),
            uid: self.uid,
            gid: self.gid,
            size: index_size(self.size),
        }
    }
}

/// The stat data of one index entry, as git stores it: nine 32-bit fields.
/// The entry's mode is not stat data; it is [`Mode::as_u32`].
///
/// On disk the fields appear in this order, with the mode between `ino`
/// and `uid`, each as a big-endian `u32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IndexStat {
    /// ctime, seconds.
    pub ctime_sec: u32,
    /// ctime, nanoseconds.
    pub ctime_nsec: u32,
    /// mtime, seconds.
    pub mtime_sec: u32,
    /// mtime, nanoseconds.
    pub mtime_nsec: u32,
    /// Device number. Always [`INDEX_DEV`].
    pub dev: u32,
    /// Low 32 bits of the inode number.
    pub ino: u32,
    /// Owner user id.
    pub uid: u32,
    /// Owner group id.
    pub gid: u32,
    /// Size as git truncates it ([`index_size`]).
    pub size: u32,
}

impl IndexStat {
    /// The stat data for the index entry of a file or symlink of the
    /// directory whose path hash is `dir`, in the view of `owner`. `None`
    /// for a tree, which has no index entry, and for a gitlink: git does
    /// not compare stat data of gitlinks (`ce_match_stat_basic`), and a
    /// writer stores zeros for them as `git read-tree` does.
    ///
    /// It has no collision table and needs none: a replacement number has
    /// the same low 32 bits, and git compares no others. Costs one BLAKE3
    /// call and one XXH3 call, and does not allocate.
    #[must_use]
    pub fn for_entry(entry: &TreeEntryRef<'_>, dir: &PathHash, owner: Owner) -> Option<IndexStat> {
        StatFields::for_file(entry, dir, owner).map(|fields| fields.index_stat())
    }
}

/// A timestamp in seconds as git stores it in an index: the low 32 bits
/// (`(unsigned int)st->st_mtime` in `fill_stat_data`).
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "keeping the low 32 bits is the rule being implemented"
)]
pub const fn index_time(seconds: i64) -> u32 {
    seconds as u32
}

/// An inode number as git stores it in an index: the low 32 bits
/// (`sd->sd_ino = st->st_ino` into an `unsigned int`).
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    reason = "keeping the low 32 bits is the rule being implemented"
)]
pub const fn index_ino(ino: u64) -> u32 {
    ino as u32
}

/// A file size as git stores it in an index (`munge_st_size` in
/// `statinfo.c`): the low 32 bits, except that a non-empty file whose size
/// is a multiple of 4 GiB is stored as `0x8000_0000`.
///
/// The exception exists because git reads a stored size of zero on a
/// non-empty blob as "must be re-read" (`ce_match_stat_basic`). A writer
/// that stored plain zero there would make git read the file on every
/// status.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    reason = "keeping the low 32 bits is the rule being implemented"
)]
pub const fn index_size(size: u64) -> u32 {
    let low = size as u32;
    if low == 0 && size != 0 { 0x8000_0000 } else { low }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::ino::{self, InoKey};
    use crate::testing::{any_oid, any_sha256, config, valid_name, valid_path};

    const OWNER: Owner = Owner { uid: 1000, gid: 1001 };
    const COMMIT: Oid = Oid::from_bytes([0xcc; 20]);

    fn oid(hex: &str) -> Oid {
        hex.parse().unwrap()
    }

    /// Fixed inputs with fixed outputs. See `ino::tests::golden_values`.
    #[test]
    fn golden_times() {
        assert_eq!(STAT_CONTRACT_VERSION, 1);
        assert_eq!(CLEAN_MTIME_BASE, 1_000_000_000);
        assert_eq!(CLEAN_MTIME_WINDOW, 33_554_432);
        assert_eq!(CLEAN_MTIME_LAST, 1_033_554_431);
        assert_eq!(clean_mtime(&Oid::ZERO), 1_000_000_000);
        assert_eq!(clean_mtime(&Oid::from_bytes([0xff; 20])), 1_033_554_431);
        // The empty blob ends in e48c5391; the low 25 bits are 0x8c5391.
        let empty_blob = oid("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(clean_mtime(&empty_blob), 1_000_000_000 + 0x008c_5391);
        // The empty tree ends in fbee4904; the low 25 bits are 0x1ee4904.
        let empty_tree = oid("4b825dc642cb6eb9a060e54bf8d69288fbee4904");
        assert_eq!(clean_mtime(&empty_tree), 1_000_000_000 + 0x01ee_4904);
        // The empty LFS object, the SHA-256 of no bytes, ends in 7852b855;
        // the low 25 bits are 0x52b855. A pointer of size 0 resolves to it.
        let empty_object: Sha256 =
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".parse().unwrap();
        assert_eq!(clean_mtime_of_lfs(&empty_object), 1_000_000_000 + 0x0052_b855);
        let pointer = TreeEntryRef::new(b"f", Mode::Regular, empty_blob, 0, Some(empty_object));
        assert_eq!(pointer.unwrap().clean_mtime(), 1_005_421_141);
    }

    #[test]
    fn a_regular_file() {
        let blob = oid("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        let entry = TreeEntryRef::new(b"main.rs", Mode::Regular, blob, 0, None).unwrap();
        let dir = PathHash::of_path(b"src");
        let ino = entry.file_ino(OWNER, &dir).unwrap();
        let fields = StatFields::for_file(&entry, &dir, OWNER).unwrap();
        assert_eq!(
            fields,
            StatFields {
                ino,
                mode: 0o100_644,
                size: 0,
                mtime_sec: 1_009_196_433,
                ctime_sec: 1_009_196_433,
                uid: 1000,
                gid: 1001,
            }
        );
        assert_eq!(StatFields::for_entry(&entry, ino, OWNER), Ok(fields));
        assert_eq!(
            fields.index_stat(),
            IndexStat {
                ctime_sec: 1_009_196_433,
                ctime_nsec: 0,
                mtime_sec: 1_009_196_433,
                mtime_nsec: 0,
                dev: 0,
                ino: index_ino(ino),
                uid: 1000,
                gid: 1001,
                size: 0,
            }
        );
        assert_eq!(IndexStat::for_entry(&entry, &dir, OWNER), Some(fields.index_stat()));
    }

    #[test]
    fn modes_by_kind() {
        let blob = Oid::from_bytes([7; 20]);
        let sha = Sha256::from_bytes([8; 32]);
        let mode_of = |mode, lfs| {
            let entry = TreeEntryRef::new(b"x", mode, blob, 0, lfs).unwrap();
            StatFields::for_file(&entry, &PathHash::ROOT, OWNER).map(|f| f.mode)
        };
        assert_eq!(mode_of(Mode::Regular, None), Some(0o100_644));
        assert_eq!(mode_of(Mode::Executable, None), Some(0o100_755));
        assert_eq!(mode_of(Mode::Symlink, None), Some(0o120_777));
        assert_eq!(mode_of(Mode::Regular, Some(sha)), Some(0o100_644));
        assert_eq!(mode_of(Mode::Executable, Some(sha)), Some(0o100_755));
        assert_eq!(mode_of(Mode::Tree, None), None);
        assert_eq!(mode_of(Mode::Gitlink, None), None);
    }

    #[test]
    fn an_lfs_file_reports_the_content_size() {
        let pointer = Oid::from_bytes([3; 20]);
        let sha = Sha256::from_bytes([4; 32]);
        let entry = TreeEntryRef::new(b"big.bin", Mode::Regular, pointer, 6_000_000_000, Some(sha))
            .unwrap();
        let fields = StatFields::for_file(&entry, &PathHash::ROOT, OWNER).unwrap();
        assert_eq!(fields.size, 6_000_000_000);
        // The time of the LFS object, not of the pointer blob. This line
        // asserted the pointer blob's time until review round 2: with it,
        // one inode key had two times (the next test).
        assert_eq!(fields.mtime_sec, clean_mtime_of_lfs(&sha));
        assert_eq!(fields.mtime_sec, 1_000_000_000 + 0x0004_0404);
        assert_ne!(fields.mtime_sec, clean_mtime(&pointer));
        assert_eq!(fields.index_stat().size, 1_705_032_704, "6e9 modulo 2^32");
        // The same pointer shown as a plain blob is another file.
        let unresolved = TreeEntryRef::new(b"big.bin", Mode::Regular, pointer, 130, None).unwrap();
        assert_ne!(
            unresolved.file_ino(OWNER, &PathHash::ROOT),
            entry.file_ino(OWNER, &PathHash::ROOT)
        );
    }

    /// A kernel inode has one mtime, so entries with one inode key must
    /// have one set of contract fields. Two pointer blobs that name one
    /// LFS object (two spellings of one pointer, both of which git-lfs
    /// smudges to the same bytes) are one key.
    ///
    /// This failed until review round 2, when the time of an LFS file
    /// came from its pointer blob: `left: mtime_sec: 1016843009`, `right:
    /// mtime_sec: 1000131586` under one inode number.
    #[test]
    fn one_inode_key_has_one_set_of_fields() {
        let sha = Sha256::from_bytes([4; 32]);
        let entry = |pointer_blob: u8| {
            let pointer = Oid::from_bytes([pointer_blob; 20]);
            TreeEntryRef::new(b"big.bin", Mode::Regular, pointer, 40, Some(sha)).unwrap()
        };
        let (canonical, crlf) = (entry(1), entry(2));
        let key = |entry: &TreeEntryRef<'_>| entry.ino_key(OWNER, &COMMIT, &PathHash::ROOT);
        assert_eq!(key(&canonical), key(&crlf));
        let fields = |entry: &TreeEntryRef<'_>| {
            StatFields::for_entry(entry, key(entry).natural_ino(), OWNER).unwrap()
        };
        assert_eq!(fields(&canonical), fields(&crlf), "one inode key, two sets of lstat fields");
        assert_eq!(
            IndexStat::for_entry(&canonical, &PathHash::ROOT, OWNER),
            IndexStat::for_entry(&crlf, &PathHash::ROOT, OWNER),
            "one inode key, two sets of index words"
        );
    }

    #[test]
    fn directories_use_the_tree_oid_and_a_directory_number() {
        let tree = oid("4b825dc642cb6eb9a060e54bf8d69288fbee4904");
        let entry = TreeEntryRef::new(b"dir", Mode::Tree, tree, 0, None).unwrap();
        let ino = entry.ino_key(OWNER, &COMMIT, &PathHash::ROOT).natural_ino();
        let expected = StatFields {
            ino,
            mode: 0o040_755,
            size: 0,
            mtime_sec: clean_mtime(&tree),
            ctime_sec: clean_mtime(&tree),
            uid: 1000,
            gid: 1001,
        };
        assert_eq!(StatFields::for_entry(&entry, ino, OWNER), Ok(expected));
        assert_eq!(StatFields::for_root_tree(&tree, ino, OWNER), Ok(expected));
        assert_eq!(StatFields::for_file(&entry, &PathHash::ROOT, OWNER), None);
        assert_eq!(IndexStat::for_entry(&entry, &PathHash::ROOT, OWNER), None);

        let gitlink = TreeEntryRef::new(b"dir", Mode::Gitlink, tree, 0, None).unwrap();
        assert_eq!(StatFields::for_entry(&gitlink, ino, OWNER), Ok(expected));
        assert_eq!(IndexStat::for_entry(&gitlink, &PathHash::ROOT, OWNER), None);

        // A replacement is a directory number too.
        let replacement = ino::replacement_ino(4, ino).unwrap();
        assert_eq!(
            StatFields::for_entry(&entry, replacement, OWNER).map(|f| f.ino),
            Ok(replacement)
        );
        assert!(StatFields::for_root_tree(&tree, replacement, OWNER).is_ok());

        // Anything else is refused.
        for bad in [0, 1, ino::FILE_INO_FIRST, ino::DIR_INO_FIRST - 1, ino::INO_END, u64::MAX] {
            let refused = Err(StatError::NotADirIno { ino: bad });
            assert_eq!(StatFields::for_entry(&entry, bad, OWNER), refused);
            assert_eq!(StatFields::for_entry(&gitlink, bad, OWNER), refused);
            assert_eq!(StatFields::for_root_tree(&tree, bad, OWNER), refused);
        }
    }

    #[test]
    fn a_file_rejects_a_number_outside_the_file_ranges() {
        let blob = Oid::from_bytes([0x42; 20]);
        for mode in [Mode::Regular, Mode::Executable, Mode::Symlink] {
            let entry = TreeEntryRef::new(b"f", mode, blob, 5, None).unwrap();
            let natural = entry.file_ino(OWNER, &PathHash::ROOT).unwrap();
            for bad in [0, 1, ino::DIR_INO_FIRST, ino::INO_END - 1, ino::INO_END, u64::MAX] {
                assert_eq!(
                    StatFields::for_entry(&entry, bad, OWNER),
                    Err(StatError::NotAFileIno { ino: bad })
                );
            }
            // Its replacement is accepted and changes nothing git can see.
            let replacement = ino::replacement_ino(9, natural).unwrap();
            let with_replacement = StatFields::for_entry(&entry, replacement, OWNER).unwrap();
            let with_natural = StatFields::for_entry(&entry, natural, OWNER).unwrap();
            assert_eq!(with_replacement.ino, replacement);
            assert_eq!(with_replacement.index_stat(), with_natural.index_stat());
        }
    }

    #[test]
    fn index_truncation_examples() {
        assert_eq!(index_time(0), 0);
        assert_eq!(index_time(1_000_000_000), 1_000_000_000);
        assert_eq!(index_time((1 << 32) + 12_345), 12_345);
        assert_eq!(index_time(-1), u32::MAX);

        assert_eq!(index_ino(0x1e9d_e29b_b2d1_d643), 0xb2d1_d643);
        assert_eq!(index_ino(u64::MAX), u32::MAX);

        assert_eq!(index_size(0), 0);
        assert_eq!(index_size(1), 1);
        assert_eq!(index_size(u64::from(u32::MAX)), u32::MAX);
        assert_eq!(index_size(1 << 32), 0x8000_0000);
        assert_eq!(index_size((1 << 32) + 1), 1);
        assert_eq!(index_size(3 << 32), 0x8000_0000);
        assert_eq!(index_size((1 << 32) + 0x8000_0000), 0x8000_0000);
        assert_eq!(index_size(0x8000_0000), 0x8000_0000);
    }

    /// git's `munge_st_size` from `statinfo.c`, transcribed.
    fn git_munge_st_size(st_size: u64) -> u32 {
        let sd_size = u32::try_from(st_size & 0xffff_ffff).unwrap();
        if sd_size == 0 && st_size != 0 { 0x8000_0000 } else { sd_size }
    }

    fn any_entry_parts() -> impl Strategy<Value = (Mode, Oid, u64, Option<Sha256>)> {
        (
            proptest::sample::select(Mode::ALL.to_vec()),
            any_oid(),
            prop_oneof![0u64..10_000, any::<u64>().prop_map(|s| s >> 1)],
            proptest::option::of(any_sha256()),
        )
            .prop_map(|(mode, oid, size, lfs)| {
                let is_file = matches!(mode, Mode::Regular | Mode::Executable);
                let is_dir = matches!(mode, Mode::Tree | Mode::Gitlink);
                (mode, oid, if is_dir { 0 } else { size }, lfs.filter(|_| is_file))
            })
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn clean_times_are_in_the_window(oid in any_oid()) {
            let time = clean_mtime(&oid);
            prop_assert!((CLEAN_MTIME_BASE..=CLEAN_MTIME_LAST).contains(&time));
            // The written construction, the slow way.
            let tail = u32::from_be_bytes(oid.as_bytes()[16..].try_into().unwrap());
            prop_assert_eq!(time, CLEAN_MTIME_BASE + i64::from(tail % (1 << 25)));
            // It fits an index field without truncation.
            prop_assert_eq!(i64::from(index_time(time)), time);
        }

        /// Only the last four bytes of the oid decide the time.
        #[test]
        fn only_the_tail_decides_the_time(a in any_oid(), b in any_oid()) {
            let mut mixed = *a.as_bytes();
            mixed[16..].copy_from_slice(&b.as_bytes()[16..]);
            prop_assert_eq!(clean_mtime(&Oid::from_bytes(mixed)), clean_mtime(&b));
        }

        #[test]
        fn truncations_match_git(seconds in any::<i64>(), ino in any::<u64>(), size in any::<u64>()) {
            let low_seconds = u64::try_from(seconds.rem_euclid(1 << 32)).unwrap();
            prop_assert_eq!(u64::from(index_time(seconds)), low_seconds);
            prop_assert_eq!(u64::from(index_ino(ino)), ino % (1 << 32));
            prop_assert_eq!(index_size(size), git_munge_st_size(size));
            // A non-empty file never gets the "must re-read" marker.
            prop_assert_eq!(index_size(size) == 0, size == 0);
        }

        /// The mount (natural number or replacement) and the index writer
        /// agree on everything git compares, for any entry at any path.
        #[test]
        fn mount_and_index_writer_agree(
            parts in any_entry_parts(),
            dir_path in valid_path(),
            name in valid_name(),
            uid in any::<u32>(),
            gid in any::<u32>(),
        ) {
            let (mode, oid, size, lfs) = parts;
            let owner = Owner { uid, gid };
            let entry = TreeEntryRef::new(&name, mode, oid, size, lfs).unwrap();
            let dir = PathHash::of_path(&dir_path);

            // The mount side: the key's natural number, as its node
            // table issues it when no other key holds it.
            let key = entry.ino_key(owner, &COMMIT, &dir);
            let natural = key.natural_ino();
            let mount = StatFields::for_entry(&entry, natural, owner).unwrap();

            prop_assert!(mount.ino < ino::INO_END);
            prop_assert!(mount.ino > ino::FUSE_ROOT_INO);
            prop_assert_eq!(mount.mode, mode.lstat_mode());
            prop_assert_eq!(mount.size, size);
            // The time of the content: the LFS object when there is one.
            let time = match lfs {
                Some(sha256) => clean_mtime_of_lfs(&sha256),
                None => clean_mtime(&oid),
            };
            prop_assert_eq!(mount.mtime_sec, time);
            prop_assert_eq!(mount.ctime_sec, mount.mtime_sec);
            prop_assert_eq!((mount.uid, mount.gid), (uid, gid));

            // The mount side again, had the number been taken: a replacement.
            let replacement = ino::replacement_ino(7, natural).unwrap();
            let displaced = StatFields::for_entry(&entry, replacement, owner).unwrap();

            // The index side.
            let is_file_key = matches!(key, InoKey::File { .. });
            match IndexStat::for_entry(&entry, &dir, owner) {
                Some(index) => {
                    prop_assert!(is_file_key);
                    prop_assert_eq!(index, mount.index_stat());
                    prop_assert_eq!(index, displaced.index_stat());
                    prop_assert_eq!((index.mtime_nsec, index.ctime_nsec, index.dev), (0, 0, 0));
                }
                None => {
                    prop_assert!(matches!(mode, Mode::Tree | Mode::Gitlink));
                    prop_assert!(!is_file_key);
                }
            }
        }

        /// INV-STAT-CONTRACT and INV-CLEAN-TIME for any two entries that
        /// show the same content under one name: whatever object the tree
        /// stores for them (two pointer blobs for one LFS object), they
        /// are one inode key, and one key has one set of lstat fields and
        /// one set of index words. The size is the content's, so it is the
        /// same for both (`TreeEntryRef::new` says who checks that).
        #[test]
        fn one_key_has_one_set_of_fields(
            stored_a in any_oid(),
            stored_b in any_oid(),
            sha256 in any_sha256(),
            size in 0u64..1 << 40,
            executable in any::<bool>(),
            dir_path in valid_path(),
            name in valid_name(),
        ) {
            let mode = if executable { Mode::Executable } else { Mode::Regular };
            let dir = PathHash::of_path(&dir_path);
            let a = TreeEntryRef::new(&name, mode, stored_a, size, Some(sha256)).unwrap();
            let b = TreeEntryRef::new(&name, mode, stored_b, size, Some(sha256)).unwrap();
            let key = a.ino_key(OWNER, &COMMIT, &dir);
            prop_assert_eq!(key, b.ino_key(OWNER, &COMMIT, &dir));
            let ino = key.natural_ino();
            let fields = StatFields::for_entry(&a, ino, OWNER).unwrap();
            prop_assert_eq!(fields, StatFields::for_entry(&b, ino, OWNER).unwrap());
            prop_assert_eq!(fields.mtime_sec, clean_mtime_of_lfs(&sha256));
            prop_assert!((CLEAN_MTIME_BASE..=CLEAN_MTIME_LAST).contains(&fields.mtime_sec));
            let index = IndexStat::for_entry(&a, &dir, OWNER);
            prop_assert_eq!(index, IndexStat::for_entry(&b, &dir, OWNER));
            prop_assert_eq!(index, Some(fields.index_stat()));
            // The same blob shown unresolved, as pointer text, is other
            // content: another key, and the time of the blob.
            let text = TreeEntryRef::new(&name, mode, stored_a, 130, None).unwrap();
            prop_assert_ne!(text.ino_key(OWNER, &COMMIT, &dir), key);
            prop_assert_eq!(text.clean_mtime(), clean_mtime(&stored_a));
        }

        /// The time of an LFS object is the same construction as the time
        /// of a git object, on the last four bytes of its id.
        #[test]
        fn lfs_times_are_in_the_window(sha256 in any_sha256()) {
            let time = clean_mtime_of_lfs(&sha256);
            let tail = u32::from_be_bytes(sha256.as_bytes()[28..].try_into().unwrap());
            prop_assert_eq!(time, CLEAN_MTIME_BASE + i64::from(tail % (1 << 25)));
            let mut oid = [0u8; 20];
            oid[16..].copy_from_slice(&sha256.as_bytes()[28..]);
            prop_assert_eq!(time, clean_mtime(&Oid::from_bytes(oid)));
        }

        /// Equal content at two paths of one snapshot gets two inodes: the
        /// property experiment E1 of the architecture document demands.
        #[test]
        fn equal_content_at_two_paths_is_two_inodes(
            oid in any_oid(), a in valid_path(), b in valid_path(),
        ) {
            let entry = |path: &[u8]| {
                let (dir, name) = crate::path::split_parent(path);
                let entry = TreeEntryRef::new(name, Mode::Regular, oid, 1, None).unwrap();
                StatFields::for_file(&entry, &PathHash::of_path(dir), OWNER).unwrap()
            };
            let (at_a, at_b) = (entry(&a), entry(&b));
            prop_assert_eq!(at_a.ino == at_b.ino, a == b);
            // Everything else about equal content is equal.
            prop_assert_eq!(StatFields { ino: 0, ..at_a }, StatFields { ino: 0, ..at_b });
        }
    }
}
