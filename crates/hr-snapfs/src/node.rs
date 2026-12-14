//! The node table.
//!
//! The kernel names a file by the node id snapfs issued in a LOOKUP reply
//! and keeps using that id for as long as it caches the inode: with
//! infinite timeouts, until reclaim. A restarted snapfs must resolve every
//! id the kernel holds, so the table lives in memory the holder owns and
//! hands to each snapfs (architecture, section 5.4; `hr_fuse::mem`).
//!
//! ## Memory layout
//!
//! The memory is 64-bit little-endian words, every access an atomic load
//! or store (`hr_fuse::NodeMem::words`). Layout version 1.0: a header of
//! [`HEADER_WORDS`] words, a snapshot area, then the slot array.
//!
//! ```text
//! header
//!   w0  magic              "HRNODES\0"; written last when a table is formatted
//!   w1  version            major u32 (low half) | minor u32 (high half)
//!   w2  slot_words u32 (low) | header_words u32 (high)
//!   w3  slots_used         atomic: slots ever published; only grows
//!   w4  snapshots_used     atomic: snapshot entries published; only grows
//!   w5  session            the holder's session generation
//!   w6  snapshot_capacity  entries the snapshot area holds, fixed at format
//!   w7  replacements       atomic: replacement serials used; only grows
//!   rest zero
//! snapshot entry, 8 words, index = position; written once, never reused
//!   w0  view.contract u32 (low) | view.uid u32 (high)
//!   w1  view.gid u32 (low) | state u32 (high): 1 served, 2 invalidated
//!   w2..w4  commit, 20 bytes, zero padded
//!   w5..w7  root_tree, 20 bytes, zero padded
//! slot, 10 words (80 bytes)
//!   w0  ino                the node id; 0: free, or being written
//!   w1  kind u8 | flags u8 | generation u16 | snapshot u32
//!   w2,w3  path_hash       hr_core::PathHash of the node's path
//!   w4..w6 low half  tree  20 bytes: a directory's own tree; a gitlink's
//!                          commit id; for a file, a tree that lists it;
//!                          for a view directory, its view (contract,
//!                          uid, gid: three u32)
//!   w6 high half  entry_index u32: file: position of its entry in `tree`
//!   w7  parent u32 | parent_generation u16 | reserved u16
//!   w8  lookups u48 (low) | generation u16 (high)
//!                          atomic: the lookup count the kernel holds,
//!                          under the generation it was counted for
//!   w9  reserved, zero
//! ```
//!
//! `kind`: 1 regular, 2 executable, 3 symlink, 4 directory, 5 gitlink,
//! 6 commit root, 7 view directory. `flags`: bit 0 replacement id
//! (collision), bit 1 LFS. `snapshot` of a view directory and `parent` of
//! a node without one are `0xffff_ffff`.
//!
//! A reader accepts a higher minor version (fields added in reserved
//! words and bits) and refuses another major version. Another major
//! version cannot be adopted while the kernel holds ids that only the old
//! table resolves: it is a session change (`hr_fuse::holder`,
//! "Compatibility").
//!
//! ## What a slot holds, and why
//!
//! A request arrives with a node id and nothing else: with zero-message
//! opens there is no handle and no path. Whatever a request needs must
//! come from the slot, also in a snapfs that was started a second ago.
//!
//! - **`snapshot`**: the index of the snapshot entry through which the
//!   node was first issued. It gives every node its view (GETATTR needs
//!   the owner for `st_uid` and `st_gid`; the key of a file carries it)
//!   and gives a file a commit, although a file node is shared by every
//!   commit that holds the same content at the same path. That
//!   first-seen commit is the unit of the fetcher's bulk switch. Snapshot
//!   entries are never reused, so the reference never dangles.
//! - **`tree` and `entry_index`**: enough to find a file's tree entry
//!   (mode, content id, size) with no path. Collection keeps every tree
//!   a live slot references ([`NodeTable::referenced_trees`]).
//! - **`parent` and `parent_generation`**: the slot of the directory the
//!   node was first looked up in. It is a hint for the neighbour planner
//!   (the tree that lists a file's directory), never needed for a
//!   correct answer. A kernel inode can outlive its parent's, so the
//!   hint is checked before use: the parent slot must be a directory
//!   with the generation recorded here, and for a file its tree must be
//!   the file's `tree` ([`NodeTable::parent_of`]). A hint that fails the
//!   check is absent.
//!
//! ## Rules
//!
//! - **Publish order.** A new slot is written with `ino` last, then
//!   `slots_used` is raised. A reader in another process (the next
//!   snapfs) therefore never sees a half-written slot.
//! - **Reuse.** A slot whose `lookups` reached zero by FORGET is dead:
//!   the kernel no longer holds its id. Dead slots go on an in-process
//!   free list and are issued again before the array grows, so the table
//!   is bounded by what the kernel holds, not by what was ever looked up.
//!   Reuse stores `ino = 0`, raises `generation`, writes the fields and
//!   stores `ino` last. A lock-free reader loads `ino` and `w1`, reads
//!   the fields, and loads both again: a change means the slot was
//!   reused under it, and it reads again through the index.
//! - **Counting.** The lookup count shares its word with the generation
//!   it was counted for, and changes only by compare and swap: a LOOKUP
//!   or a FORGET that read a slot and lost a race with its reuse fails
//!   the swap instead of counting for another node.
//! - **Revival.** A LOOKUP of a key whose dead slot was not yet reused
//!   takes that slot again, under the same id, and writes it afresh: its
//!   tree is then one the store held when the kernel was last told about
//!   the node.
//! - **Keys and collisions.** The key of a node is `hr_core::InoKey`,
//!   which carries the view's owner: the same file in two views is two
//!   nodes. Its id is the key's natural number (`hr_core::file_ino`,
//!   `hr_core::dir_ino`). Two keys with one natural number are a
//!   collision: hr-core computes numbers and this table is what detects
//!   that, by rebuilding the key of the slot that holds the number (for
//!   a file, from its tree entry in the store). The key that arrives
//!   second gets `hr_core::replacement_ino` and a record in the durable
//!   collisions table, so that both keep their ids after a reboot. Git
//!   compares only the low 32 bits, which a replacement keeps. A view
//!   directory has the key of a directory at the root of the all-zero
//!   commit, which no commit has.
//! - **Growth.** The array grows through `NodeMem::grow` up to the
//!   reservation. With no dead slot and no room, a LOOKUP of a new node
//!   fails with `EIO`, uncached, and `snapfs.nodes.reserve_bytes` against
//!   `snapfs.nodes.table_bytes` shows why; nothing is evicted, because
//!   the kernel holds every live id. The snapshot area is fixed at
//!   format: a full one refuses new commits until a session change.
//! - **Concurrency.** `get`, a `lookup` of a live node and `forget` are
//!   lock-free. Issuing, reviving and reusing a slot take one insert
//!   lock, held for a table probe; when the in-process index is three
//!   quarters full the holder of the lock also rebuilds it at twice the
//!   size, once per doubling.
//! - **Start.** The in-process index from id to slot and the free list
//!   are rebuilt by one scan: 80 bytes per slot.
//! - **A crash.** A snapfs that dies between counting a lookup and
//!   sending its reply leaves a count the kernel does not hold: that
//!   slot is never reused in this session. At most one request per
//!   thread is in that state, and a READDIRPLUS counts for every entry
//!   of its reply.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use arc_swap::ArcSwap;
use hr_common::durable::{self, DurableError, FileKind};
use hr_common::{Counter, Counters, View};
use hr_core::{ContentId, FileType, InoClass, InoKey, Oid, Owner, PathHash, Sha256};
use hr_fuse::NodeMem;
use hr_store::TreeSnapshot;

use crate::SnapfsError;

/// Words in the table header (4,096 bytes).
pub const HEADER_WORDS: usize = 512;

/// Words in one slot (80 bytes).
pub const SLOT_WORDS: usize = 10;

/// Words in one snapshot entry (64 bytes).
pub const SNAPSHOT_WORDS: usize = 8;

/// Major layout version of the table memory. Another major version is
/// refused.
pub const NODE_TABLE_MAJOR: u32 = 1;

/// Minor layout version this build writes. A reader accepts any minor of
/// its major.
pub const NODE_TABLE_MINOR: u32 = 0;

/// Snapshot entries of a production table: one per commit and view ever
/// served in a session. 64 MiB of address space, used as it fills.
pub const DEFAULT_SNAPSHOT_CAPACITY: u32 = 1 << 20;

/// The `snapshot` of a node that has none (a view directory) and the
/// `parent` of a node without a parent hint.
pub const NO_INDEX: u32 = u32::MAX;

/// The file kind of `store/collisions`: the `hr_common::durable` header,
/// then 144-byte records, appended and synced:
///
/// ```text
/// 0    holder       64 bytes   encoded key that keeps the natural id
/// 64   displaced    64 bytes   encoded key that was given a replacement
/// 128  replacement  u64le      the replacement id
/// 136  checksum     u64le      checksum64 of bytes 0..136
/// ```
///
/// An encoded key is: tag (1 file, 2 directory), three zero bytes, uid
/// u32, gid u32, then for a file path hash (16), content tag (1 blob, 2
/// LFS), content id (32, zero padded), type byte; for a directory commit
/// (20) and path hash (16); zero padded to 64 bytes. The file belongs to
/// one stat contract version, which its header's format version tracks.
pub const COLLISIONS_FILE: FileKind =
    FileKind { magic: *b"HRCOLLS\0", name: "collisions", version: 1 };

/// Length of one record of the collisions file.
pub const COLLISION_RECORD_LEN: usize = 144;

/// Bytes before the first record of the collisions file: the common
/// header of `hr_common::durable` and nothing more.
const COLLISIONS_HEADER_LEN: u32 = 32;

/// Length of an encoded key in a collisions record.
const ENCODED_KEY_LEN: usize = 64;

const MAGIC: u64 = u64::from_le_bytes(*b"HRNODES\0");

const H_MAGIC: usize = 0;
const H_VERSION: usize = 1;
const H_SHAPE: usize = 2;
const H_SLOTS_USED: usize = 3;
const H_SNAPSHOTS_USED: usize = 4;
const H_SESSION: usize = 5;
const H_SNAPSHOT_CAPACITY: usize = 6;
const H_REPLACEMENTS: usize = 7;

const SNAPSHOT_SERVED: u64 = 1;
const SNAPSHOT_INVALIDATED: u64 = 2;

const FLAG_REPLACEMENT: u8 = 1;
const FLAG_LFS: u8 = 2;

/// Bits of the lookup count in a slot's count word; the generation is
/// above them.
const COUNT_BITS: u32 = 48;
const COUNT_MASK: u64 = (1 << COUNT_BITS) - 1;

/// Slots the memory is grown by at a time (1 MiB), so that a growth is
/// rare against the lookups that fill it.
const GROW_WORDS: usize = 1 << 17;

/// How often a lock-free reader tries again when the slot it reads is
/// rewritten under it, before it reports the id as unknown.
const READ_RETRIES: usize = 64;

const ORDER: Ordering = Ordering::SeqCst;

/// What kind of node a slot is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum NodeKind {
    /// A regular file.
    Regular = 1,
    /// An executable file.
    Executable = 2,
    /// A symbolic link.
    Symlink = 3,
    /// A directory of a snapshot.
    Directory = 4,
    /// A gitlink: an empty directory.
    Gitlink = 5,
    /// The root directory of a snapshot, `<view>/<commit>`.
    CommitRoot = 6,
    /// A view directory, `<view>`.
    ViewDir = 7,
}

impl NodeKind {
    /// Whether the node is a file or a symlink: something with content.
    #[must_use]
    pub const fn has_content(self) -> bool {
        matches!(self, NodeKind::Regular | NodeKind::Executable | NodeKind::Symlink)
    }

    /// Whether the node can be the parent of another: a directory with
    /// entries.
    #[must_use]
    pub const fn lists_entries(self) -> bool {
        matches!(self, NodeKind::Directory | NodeKind::CommitRoot | NodeKind::ViewDir)
    }

    /// The kind of a file with this type.
    #[must_use]
    pub const fn of_file(file_type: FileType) -> NodeKind {
        match file_type {
            FileType::Regular => NodeKind::Regular,
            FileType::Executable => NodeKind::Executable,
            FileType::Symlink => NodeKind::Symlink,
        }
    }

    /// The file type of a kind with content.
    #[must_use]
    pub const fn file_type(self) -> Option<FileType> {
        match self {
            NodeKind::Regular => Some(FileType::Regular),
            NodeKind::Executable => Some(FileType::Executable),
            NodeKind::Symlink => Some(FileType::Symlink),
            NodeKind::Directory | NodeKind::Gitlink | NodeKind::CommitRoot | NodeKind::ViewDir => {
                None
            }
        }
    }

    const fn from_u8(raw: u8) -> Option<NodeKind> {
        Some(match raw {
            1 => NodeKind::Regular,
            2 => NodeKind::Executable,
            3 => NodeKind::Symlink,
            4 => NodeKind::Directory,
            5 => NodeKind::Gitlink,
            6 => NodeKind::CommitRoot,
            7 => NodeKind::ViewDir,
            _ => return None,
        })
    }
}

/// One entry of the snapshot area: a commit served in a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotEntry {
    /// The view.
    pub view: View,
    /// The commit.
    pub commit: Oid,
    /// Its root tree.
    pub root_tree: Oid,
    /// False once the commit's directory was invalidated in the kernel
    /// before its trees were dropped.
    pub served: bool,
}

/// Where a node's parent hint points: a slot and the generation it had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotRef {
    /// The slot's index.
    pub slot: u32,
    /// The slot's generation when the reference was taken.
    pub generation: u16,
}

/// A resolved node: everything a request needs, read from one slot and
/// the snapshot entry it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    /// The node id.
    pub ino: u64,
    /// The slot that holds it, for a child's parent hint.
    pub at: SlotRef,
    /// The kind.
    pub kind: NodeKind,
    /// Whether the content is a resolved LFS object.
    pub lfs: bool,
    /// Whether the id is a replacement: another key holds the natural
    /// number of this node's key.
    pub replaced: bool,
    /// The index of the snapshot entry the node was first issued under;
    /// [`NO_INDEX`] for a view directory.
    pub snapshot: u32,
    /// The view: always known, for files too.
    pub view: View,
    /// The commit the node was first issued under. A directory belongs
    /// to it; a file may be shared by later commits. All zero for a view
    /// directory.
    pub commit: Oid,
    /// A directory's own tree; a gitlink's commit id; for a file, a tree
    /// that lists it. All zero for a view directory.
    pub tree: Oid,
    /// For a file: the position of its entry in `tree`.
    pub entry_index: u32,
    /// The hash of the node's path.
    pub path_hash: PathHash,
}

/// A node to issue: what a LOOKUP or a READDIRPLUS found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewNode<'a> {
    /// The key: decides the id and detects collisions. For a view
    /// directory: [`view_dir_key`].
    pub key: &'a InoKey,
    /// The kind.
    pub kind: NodeKind,
    /// Whether the content is a resolved LFS object.
    pub lfs: bool,
    /// The view the node belongs to.
    pub view: View,
    /// The snapshot entry of the directory it was found in; [`NO_INDEX`]
    /// for a view directory.
    pub snapshot: u32,
    /// As [`Node::tree`].
    pub tree: Oid,
    /// As [`Node::entry_index`].
    pub entry_index: u32,
    /// The hash of its path.
    pub path_hash: PathHash,
    /// The directory it was found in; `None` for a view directory.
    pub parent: Option<SlotRef>,
}

/// The key of a view directory: a directory at the root of the all-zero
/// commit, which no commit has, in the view's owner. Its natural number
/// is in the directory range, so `hr_core::StatFields` accepts it.
#[must_use]
pub fn view_dir_key(view: View) -> InoKey {
    InoKey::Dir { owner: view.owner(), commit: Oid::ZERO, path: PathHash::ROOT }
}

/// One slot as a reader saw it, consistent: `ino` and the generation
/// were the same before and after the fields were read.
#[derive(Debug, Clone, Copy)]
struct RawSlot {
    slot: u32,
    ino: u64,
    kind: NodeKind,
    flags: u8,
    generation: u16,
    snapshot: u32,
    path_hash: PathHash,
    tree: Oid,
    entry_index: u32,
    parent: u32,
    parent_generation: u16,
}

fn pack_kind_word(kind: NodeKind, flags: u8, generation: u16, snapshot: u32) -> u64 {
    u64::from(kind as u8)
        | (u64::from(flags) << 8)
        | (u64::from(generation) << 16)
        | (u64::from(snapshot) << 32)
}

const fn low_u32(word: u64) -> u32 {
    (word & 0xffff_ffff) as u32
}

const fn high_u32(word: u64) -> u32 {
    (word >> 32) as u32
}

const fn generation_of_kind_word(word: u64) -> u16 {
    ((word >> 16) & 0xffff) as u16
}

const fn pack_count(generation: u16, count: u64) -> u64 {
    ((generation as u64) << COUNT_BITS) | (count & COUNT_MASK)
}

const fn count_generation(word: u64) -> u16 {
    (word >> COUNT_BITS) as u16
}

/// Twenty bytes as two and a half words, little-endian.
fn oid_words(oid: &Oid) -> [u64; 3] {
    let bytes = oid.as_bytes();
    let mut padded = [0u8; 24];
    padded[..20].copy_from_slice(bytes);
    let word = |at: usize| {
        let mut part = [0u8; 8];
        part.copy_from_slice(&padded[at..at + 8]);
        u64::from_le_bytes(part)
    };
    [word(0), word(8), word(16)]
}

fn oid_from_words(words: [u64; 3]) -> Oid {
    let mut bytes = [0u8; 20];
    bytes[..8].copy_from_slice(&words[0].to_le_bytes());
    bytes[8..16].copy_from_slice(&words[1].to_le_bytes());
    bytes[16..].copy_from_slice(&words[2].to_le_bytes()[..4]);
    Oid::from_bytes(bytes)
}

fn path_hash_words(hash: &PathHash) -> [u64; 2] {
    let bytes = hash.as_bytes();
    let word = |at: usize| {
        let mut part = [0u8; 8];
        part.copy_from_slice(&bytes[at..at + 8]);
        u64::from_le_bytes(part)
    };
    [word(0), word(8)]
}

fn path_hash_from_words(words: [u64; 2]) -> PathHash {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&words[0].to_le_bytes());
    bytes[8..].copy_from_slice(&words[1].to_le_bytes());
    PathHash::from_bytes(bytes)
}

/// A view in the `tree` field of a view directory's slot.
fn view_as_tree(view: View) -> Oid {
    let mut bytes = [0u8; 20];
    bytes[..4].copy_from_slice(&view.contract.to_le_bytes());
    bytes[4..8].copy_from_slice(&view.uid.to_le_bytes());
    bytes[8..12].copy_from_slice(&view.gid.to_le_bytes());
    Oid::from_bytes(bytes)
}

fn view_from_tree(tree: &Oid) -> View {
    let bytes = tree.as_bytes();
    let part =
        |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    View { contract: part(0), uid: part(4), gid: part(8) }
}

/// The key of a node as the collisions file stores it.
fn encode_key(key: &InoKey) -> [u8; ENCODED_KEY_LEN] {
    let mut out = [0u8; ENCODED_KEY_LEN];
    let owner = |out: &mut [u8; ENCODED_KEY_LEN], owner: &Owner| {
        out[4..8].copy_from_slice(&owner.uid.to_le_bytes());
        out[8..12].copy_from_slice(&owner.gid.to_le_bytes());
    };
    match key {
        InoKey::File { owner: of, path, content, file_type } => {
            out[0] = 1;
            owner(&mut out, of);
            out[12..28].copy_from_slice(path.as_bytes());
            match content {
                ContentId::Blob(oid) => {
                    out[28] = 1;
                    out[29..29 + Oid::LEN].copy_from_slice(oid.as_bytes());
                }
                ContentId::Lfs(sha256) => {
                    out[28] = 2;
                    out[29..29 + Sha256::LEN].copy_from_slice(sha256.as_bytes());
                }
            }
            out[61] = match file_type {
                FileType::Regular => b'r',
                FileType::Executable => b'x',
                FileType::Symlink => b'l',
            };
        }
        InoKey::Dir { owner: of, commit, path } => {
            out[0] = 2;
            owner(&mut out, of);
            out[12..32].copy_from_slice(commit.as_bytes());
            out[32..48].copy_from_slice(path.as_bytes());
        }
    }
    out
}

/// The serial in a replacement id.
const fn replacement_serial(ino: u64) -> u32 {
    ((ino >> 32) & ((hr_core::ino::REPLACEMENT_SERIAL_COUNT as u64) - 1)) as u32
}

/// The in-process index from node id to slot: open addressing over
/// atomic slot references, read without a lock. An entry holds a slot
/// number plus one; the id it stands for is read from the slot itself, so
/// an entry whose slot was reused for another id is simply not a match.
struct Index {
    entries: Box<[AtomicU32]>,
    bits: u32,
}

const INDEX_EMPTY: u32 = 0;
const INDEX_TOMBSTONE: u32 = u32::MAX;
const INDEX_MIN_BITS: u32 = 10;

impl Index {
    fn with_bits(bits: u32) -> Index {
        Index { entries: (0..1usize << bits).map(|_| AtomicU32::new(INDEX_EMPTY)).collect(), bits }
    }

    /// The smallest index that holds `entries` at most half full.
    fn for_entries(entries: usize) -> Index {
        let wanted = entries.saturating_mul(2).max(1 << INDEX_MIN_BITS).next_power_of_two();
        Index::with_bits(wanted.trailing_zeros())
    }

    fn capacity(&self) -> usize {
        self.entries.len()
    }

    fn home(&self, ino: u64) -> usize {
        // A node id is a hash already, but only some of its bits; the
        // multiplication spreads whatever differs over the high bits.
        let mixed = ino.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - self.bits);
        usize::try_from(mixed).unwrap_or(0)
    }

    /// The slot that holds `ino`, as far as this index knows.
    fn find(&self, words: &[AtomicU64], offset: usize, ino: u64) -> Option<u32> {
        let mask = self.capacity() - 1;
        let mut at = self.home(ino);
        for _ in 0..self.capacity() {
            match self.entries[at].load(ORDER) {
                INDEX_EMPTY => return None,
                INDEX_TOMBSTONE => {}
                entry => {
                    let slot = entry - 1;
                    if slot_word(words, offset, slot, 0).is_some_and(|w| w.load(ORDER) == ino) {
                        return Some(slot);
                    }
                }
            }
            at = (at + 1) & mask;
        }
        None
    }

    /// Add `slot` for `ino`. The caller holds the insert lock and knows
    /// the index has room. Returns whether an empty entry was used up.
    fn insert(&self, slot: u32, ino: u64) -> bool {
        let mask = self.capacity() - 1;
        let mut at = self.home(ino);
        loop {
            match self.entries[at].load(ORDER) {
                INDEX_EMPTY => {
                    self.entries[at].store(slot + 1, ORDER);
                    return true;
                }
                INDEX_TOMBSTONE => {
                    self.entries[at].store(slot + 1, ORDER);
                    return false;
                }
                _ => at = (at + 1) & mask,
            }
        }
    }

    /// Drop the entry of `slot`, which held `ino`. The caller holds the
    /// insert lock.
    fn remove(&self, slot: u32, ino: u64) {
        let mask = self.capacity() - 1;
        let mut at = self.home(ino);
        for _ in 0..self.capacity() {
            match self.entries[at].load(ORDER) {
                INDEX_EMPTY => return,
                entry if entry == slot + 1 => {
                    self.entries[at].store(INDEX_TOMBSTONE, ORDER);
                    return;
                }
                _ => at = (at + 1) & mask,
            }
        }
    }
}

/// One link per slot for the free list, in segments that are allocated
/// as the slot array grows and never move.
struct Links {
    segments: Box<[OnceLock<Box<[AtomicU32]>>]>,
}

const LINK_FIRST_SEGMENT: usize = 1 << 10;
const LINK_SEGMENTS: usize = 24;
const LINK_UNLISTED: u32 = 0;

impl Links {
    fn new() -> Links {
        Links { segments: (0..LINK_SEGMENTS).map(|_| OnceLock::new()).collect() }
    }

    fn locate(slot: u32) -> (usize, usize) {
        let position = slot as usize + LINK_FIRST_SEGMENT;
        let segment = (usize::BITS - 1 - position.leading_zeros()) as usize - 10;
        (segment, position - (LINK_FIRST_SEGMENT << segment))
    }

    /// Make the link of `slot` exist. Called under the insert lock when a
    /// slot is published, so that a FORGET never allocates.
    fn ensure(&self, slot: u32) {
        let (segment, _) = Links::locate(slot);
        if let Some(cell) = self.segments.get(segment) {
            cell.get_or_init(|| {
                (0..LINK_FIRST_SEGMENT << segment).map(|_| AtomicU32::new(LINK_UNLISTED)).collect()
            });
        }
    }

    fn get(&self, slot: u32) -> Option<&AtomicU32> {
        let (segment, offset) = Links::locate(slot);
        self.segments.get(segment)?.get()?.get(offset)
    }
}

/// The durable collisions table, open for appends.
struct CollisionsFile {
    file: File,
    path: PathBuf,
}

impl CollisionsFile {
    fn io(&self, op: &'static str) -> impl FnOnce(std::io::Error) -> SnapfsError + '_ {
        move |source| DurableError::Io { op, path: self.path.clone(), source }.into()
    }

    fn append(&mut self, record: &[u8; COLLISION_RECORD_LEN]) -> Result<(), SnapfsError> {
        self.file.write_all(record).map_err(self.io("append to"))?;
        self.file.sync_data().map_err(self.io("sync"))
    }
}

/// What only the holder of the insert lock reads and writes.
struct Inner {
    /// Entries of the index that are not empty: slots and tombstones.
    index_filled: usize,
    /// Keys that hold a replacement id, by their encoding: the durable
    /// collisions table plus what this process found.
    displaced: HashMap<[u8; ENCODED_KEY_LEN], u64>,
    /// Slots that hold a replacement id.
    replaced_slots: Vec<u32>,
    /// Snapshot entries by view and commit.
    snapshots: HashMap<(View, Oid), u32>,
    collisions: Option<CollisionsFile>,
}

/// What a probe for a key under an id found.
enum Probe {
    /// The key holds the id and the kernel holds the node: counted.
    Counted,
    /// The key holds the id in a dead slot.
    Dead(u32),
    /// No slot holds the id.
    Absent,
    /// Another key holds the id.
    Other(RawSlot),
}

/// The node table over some memory.
pub struct NodeTable {
    mem: Box<dyn NodeMem>,
    session: u64,
    snapshot_capacity: u32,
    index: ArcSwap<Index>,
    links: Links,
    /// The free list: a stack of dead slots, pushed without a lock and
    /// popped under the insert lock. 0: empty; otherwise a slot plus one.
    free_head: AtomicU32,
    /// Slots whose lookup count is above zero.
    live: AtomicU64,
    inner: Mutex<Inner>,
    counters: OnceLock<Arc<Counters>>,
}

impl std::fmt::Debug for NodeTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeTable")
            .field("session", &self.session)
            .field("nodes", &self.len())
            .field("dead", &self.dead())
            .field("table_bytes", &self.table_bytes())
            .finish_non_exhaustive()
    }
}

/// The word `word` of slot `slot`, when the memory holds it.
fn slot_word(words: &[AtomicU64], offset: usize, slot: u32, word: usize) -> Option<&AtomicU64> {
    words.get(offset + slot as usize * SLOT_WORDS + word)
}

fn damaged(what: impl Into<String>) -> SnapfsError {
    SnapfsError::NodeTable(what.into())
}

impl NodeTable {
    /// Open the table in `mem`: format memory that holds no header (for
    /// `session`, with a snapshot area of `snapshot_capacity` entries),
    /// or adopt what a previous snapfs left and rebuild the index and the
    /// free list from it. Refuses another major layout version and a
    /// table of another session.
    pub fn open(
        mem: Box<dyn NodeMem>,
        session: u64,
        snapshot_capacity: u32,
    ) -> Result<NodeTable, SnapfsError> {
        let formatted = mem.words().get(H_MAGIC).map_or(0, |magic| magic.load(ORDER)) != 0;
        let snapshot_capacity = if formatted {
            NodeTable::check_header(mem.words(), session)?
        } else {
            NodeTable::format(mem.as_ref(), session, snapshot_capacity)?;
            snapshot_capacity
        };
        let table = NodeTable {
            mem,
            session,
            snapshot_capacity,
            index: ArcSwap::from_pointee(Index::with_bits(INDEX_MIN_BITS)),
            links: Links::new(),
            free_head: AtomicU32::new(0),
            live: AtomicU64::new(0),
            inner: Mutex::new(Inner {
                index_filled: 0,
                displaced: HashMap::new(),
                replaced_slots: Vec::new(),
                snapshots: HashMap::new(),
                collisions: None,
            }),
            counters: OnceLock::new(),
        };
        table.adopt()?;
        Ok(table)
    }

    fn format(mem: &dyn NodeMem, session: u64, snapshot_capacity: u32) -> Result<(), SnapfsError> {
        let offset = HEADER_WORDS + snapshot_capacity as usize * SNAPSHOT_WORDS;
        if mem.reserved_words() < offset + SLOT_WORDS {
            return Err(SnapfsError::NodeTableFull(
                "the reservation cannot hold the header, the snapshot area and one slot",
            ));
        }
        mem.grow(offset)?;
        let words = mem.words();
        let header = words.get(..HEADER_WORDS).ok_or_else(|| damaged("the memory did not grow"))?;
        for word in header {
            word.store(0, ORDER);
        }
        header[H_VERSION]
            .store(u64::from(NODE_TABLE_MAJOR) | (u64::from(NODE_TABLE_MINOR) << 32), ORDER);
        header[H_SHAPE].store(SLOT_WORDS as u64 | ((HEADER_WORDS as u64) << 32), ORDER);
        header[H_SESSION].store(session, ORDER);
        header[H_SNAPSHOT_CAPACITY].store(u64::from(snapshot_capacity), ORDER);
        // The magic is the publish: a table without it is formatted again.
        header[H_MAGIC].store(MAGIC, ORDER);
        Ok(())
    }

    /// Check the header of a table a previous snapfs left. Returns its
    /// snapshot capacity.
    fn check_header(words: &[AtomicU64], session: u64) -> Result<u32, SnapfsError> {
        let header = words.get(..HEADER_WORDS).ok_or_else(|| damaged("shorter than a header"))?;
        let at = |index: usize| header[index].load(ORDER);
        if at(H_MAGIC) != MAGIC {
            return Err(damaged("not a node table"));
        }
        let major = low_u32(at(H_VERSION));
        if major != NODE_TABLE_MAJOR {
            return Err(damaged(format!(
                "layout version {major}.{} is not version {NODE_TABLE_MAJOR} of this build",
                high_u32(at(H_VERSION))
            )));
        }
        if at(H_SHAPE) != (SLOT_WORDS as u64 | ((HEADER_WORDS as u64) << 32)) {
            return Err(damaged("slot or header size differs from this build's"));
        }
        if at(H_SESSION) != session {
            return Err(damaged(format!(
                "the table belongs to session {}, not to session {session}",
                at(H_SESSION)
            )));
        }
        u32::try_from(at(H_SNAPSHOT_CAPACITY)).map_err(|_| damaged("snapshot capacity"))
    }

    /// Rebuild the index, the free list and the maps from the memory.
    fn adopt(&self) -> Result<(), SnapfsError> {
        let words = self.mem.words();
        let offset = self.slots_offset_words();
        if words.len() < offset {
            return Err(damaged("shorter than its snapshot area"));
        }
        let slots_used = words[H_SLOTS_USED].load(ORDER);
        let room = ((words.len() - offset) / SLOT_WORDS) as u64;
        let slots = u32::try_from(slots_used)
            .ok()
            .filter(|_| slots_used <= room && slots_used < u64::from(NO_INDEX - 1))
            .ok_or_else(|| damaged("more slots than the memory holds"))?;
        let snapshots = u32::try_from(words[H_SNAPSHOTS_USED].load(ORDER))
            .ok()
            .filter(|used| *used <= self.snapshot_capacity)
            .ok_or_else(|| damaged("more snapshot entries than the area holds"))?;

        let mut inner = self.lock();
        for index in 0..snapshots {
            let entry = self
                .snapshot_entry_within(index, snapshots)
                .ok_or_else(|| damaged("snapshot entry"))?;
            inner.snapshots.insert((entry.view, entry.commit), index);
        }

        let index = Index::for_entries(slots as usize);
        let mut live = 0u64;
        // Highest slot first, so that the lowest free slot is reused first.
        for slot in (0..slots).rev() {
            self.links.ensure(slot);
            let base = offset + slot as usize * SLOT_WORDS;
            let ino = words[base].load(ORDER);
            if ino == 0 {
                self.push_free(slot);
                continue;
            }
            let kind_word = words[base + 1].load(ORDER);
            let count_word = words[base + 8].load(ORDER);
            if NodeKind::from_u8((kind_word & 0xff) as u8).is_none()
                || count_generation(count_word) != generation_of_kind_word(kind_word)
            {
                return Err(damaged(format!("slot {slot} is damaged")));
            }
            if index.find(words, offset, ino).is_some() {
                return Err(damaged(format!("node id {ino:#x} is in two slots")));
            }
            if index.insert(slot, ino) {
                inner.index_filled += 1;
            }
            if ((kind_word >> 8) & 0xff) as u8 & FLAG_REPLACEMENT != 0 {
                inner.replaced_slots.push(slot);
                // A table written before a crash may be ahead of its
                // serial counter by the one replacement it was issuing.
                words[H_REPLACEMENTS].fetch_max(u64::from(replacement_serial(ino)) + 1, ORDER);
            }
            if count_word & COUNT_MASK == 0 {
                self.push_free(slot);
            } else {
                live += 1;
            }
        }
        drop(inner);
        self.index.store(Arc::new(index));
        self.live.store(live, ORDER);
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Every update under the lock leaves the maps and the memory
        // consistent at each step, so a panic of one holder cannot leave
        // them half written.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Count into the process's counters from now on: `snapfs.nodes.*`.
    /// `Snapfs::new` calls it; the daemon may call it earlier, before it
    /// applies the FORGET messages the holder kept. The first call wins.
    pub fn count_into(&self, counters: Arc<Counters>) {
        let _ = self.counters.set(counters);
    }

    fn count(&self, counter: Counter) {
        if let Some(counters) = self.counters.get() {
            counters.inc(counter);
        }
    }

    /// The session the table belongs to.
    #[must_use]
    pub fn session(&self) -> u64 {
        self.session
    }

    /// Words before the first slot: the header and the snapshot area.
    #[must_use]
    pub fn slots_offset_words(&self) -> usize {
        HEADER_WORDS + self.snapshot_capacity as usize * SNAPSHOT_WORDS
    }

    /// Read one slot, consistently. `None` when the slot is free, being
    /// written, or not in the memory.
    fn read_slot(&self, words: &[AtomicU64], slot: u32) -> Option<RawSlot> {
        let base = self.slots_offset_words() + slot as usize * SLOT_WORDS;
        let slot_words = words.get(base..base + SLOT_WORDS)?;
        let at = |index: usize| slot_words[index].load(ORDER);
        for _ in 0..READ_RETRIES {
            let ino = at(0);
            if ino == 0 {
                return None;
            }
            let kind_word = at(1);
            let fields = [at(2), at(3), at(4), at(5), at(6), at(7)];
            if at(0) != ino || at(1) != kind_word {
                continue;
            }
            return Some(RawSlot {
                slot,
                ino,
                kind: NodeKind::from_u8((kind_word & 0xff) as u8)?,
                flags: ((kind_word >> 8) & 0xff) as u8,
                generation: generation_of_kind_word(kind_word),
                snapshot: high_u32(kind_word),
                path_hash: path_hash_from_words([fields[0], fields[1]]),
                tree: oid_from_words([fields[2], fields[3], fields[4] & 0xffff_ffff]),
                entry_index: high_u32(fields[4]),
                parent: low_u32(fields[5]),
                parent_generation: ((fields[5] >> 32) & 0xffff) as u16,
            });
        }
        None
    }

    /// The view and the commit a slot belongs to.
    fn origin(&self, raw: &RawSlot) -> Option<(View, Oid)> {
        if raw.kind == NodeKind::ViewDir {
            return Some((view_from_tree(&raw.tree), Oid::ZERO));
        }
        let entry = self.snapshot_entry(raw.snapshot)?;
        Some((entry.view, entry.commit))
    }

    fn resolve(&self, raw: &RawSlot) -> Option<Node> {
        let (view, commit) = self.origin(raw)?;
        Some(Node {
            ino: raw.ino,
            at: SlotRef { slot: raw.slot, generation: raw.generation },
            kind: raw.kind,
            lfs: raw.flags & FLAG_LFS != 0,
            replaced: raw.flags & FLAG_REPLACEMENT != 0,
            snapshot: raw.snapshot,
            view,
            commit,
            tree: if raw.kind == NodeKind::ViewDir { Oid::ZERO } else { raw.tree },
            entry_index: raw.entry_index,
            path_hash: raw.path_hash,
        })
    }

    /// The slot that holds `ino` now, read consistently.
    fn find(&self, words: &[AtomicU64], ino: u64) -> Option<RawSlot> {
        let offset = self.slots_offset_words();
        for _ in 0..READ_RETRIES {
            // A slot can be reused, and the index replaced, between two
            // rounds: each round starts from the index of the moment.
            let slot = self.index.load().find(words, offset, ino)?;
            match self.read_slot(words, slot) {
                Some(raw) if raw.ino == ino => return Some(raw),
                _ => {}
            }
        }
        None
    }

    /// Resolve a node id from the kernel. `None` is `ESTALE`: no slot
    /// holds the id, or the kernel forgot it. Lock-free.
    #[must_use]
    pub fn get(&self, ino: u64) -> Option<Node> {
        let words = self.mem.words();
        let raw = self.find(words, ino)?;
        let count = slot_word(words, self.slots_offset_words(), raw.slot, 8)?.load(ORDER);
        // A dead slot keeps its id until it is reused, for a revival; the
        // kernel does not hold it, and nothing is answered from it.
        if count_generation(count) != raw.generation || count & COUNT_MASK == 0 {
            return None;
        }
        self.resolve(&raw)
    }

    /// The id for a key, issuing a slot on first sight (a dead one before
    /// a new one), and count one kernel lookup. Detects collisions and
    /// returns the replacement id for the key that came second.
    ///
    /// `trees` is where the key of a file slot is rebuilt from when the
    /// number is held through another tree than `node.tree`: the content
    /// id is in the tree entry, not in the slot.
    pub fn lookup(&self, node: &NewNode<'_>, trees: &TreeSnapshot) -> Result<u64, SnapfsError> {
        self.lookup_at(node.key.natural_ino(), node, trees)
    }

    /// [`NodeTable::lookup`] with the natural number stated by the
    /// caller. Two keys with one natural number cannot be made on
    /// purpose, so this is how tests make a collision.
    #[doc(hidden)]
    pub fn lookup_at(
        &self,
        natural: u64,
        node: &NewNode<'_>,
        trees: &TreeSnapshot,
    ) -> Result<u64, SnapfsError> {
        if !matches!(InoClass::of(natural), Some(InoClass::File | InoClass::Dir)) {
            return Err(damaged(format!("{natural:#x} is not a natural node id")));
        }
        if let Probe::Counted = self.probe(natural, node, trees)? {
            return Ok(natural);
        }
        let mut inner = self.lock();
        self.lookup_locked(&mut inner, natural, node, trees)
    }

    /// Look for `node` under `ino` and count a lookup if the kernel
    /// holds it there. Lock-free.
    fn probe(
        &self,
        ino: u64,
        node: &NewNode<'_>,
        trees: &TreeSnapshot,
    ) -> Result<Probe, SnapfsError> {
        let words = self.mem.words();
        let offset = self.slots_offset_words();
        for _ in 0..READ_RETRIES {
            let Some(raw) = self.find(words, ino) else { return Ok(Probe::Absent) };
            if !self.same_key(&raw, node, trees)? {
                return Ok(Probe::Other(raw));
            }
            let Some(count) = slot_word(words, offset, raw.slot, 8) else {
                return Ok(Probe::Absent);
            };
            let mut current = count.load(ORDER);
            // The swap fails when the slot was reused meanwhile: the
            // generation in the word is then another.
            while count_generation(current) == raw.generation {
                if current & COUNT_MASK == 0 {
                    return Ok(Probe::Dead(raw.slot));
                }
                if current & COUNT_MASK == COUNT_MASK {
                    return Ok(Probe::Counted);
                }
                match count.compare_exchange_weak(current, current + 1, ORDER, ORDER) {
                    Ok(_) => return Ok(Probe::Counted),
                    Err(now) => current = now,
                }
            }
        }
        Err(damaged(format!("node id {ino:#x} does not settle")))
    }

    /// Whether the slot holds the key of `node`.
    fn same_key(
        &self,
        raw: &RawSlot,
        node: &NewNode<'_>,
        trees: &TreeSnapshot,
    ) -> Result<bool, SnapfsError> {
        if raw.path_hash != node.path_hash {
            return Ok(false);
        }
        let Some((view, commit)) = self.origin(raw) else {
            return Err(damaged(format!("slot {} names no snapshot entry", raw.slot)));
        };
        if view != node.view {
            return Ok(false);
        }
        match node.key {
            InoKey::Dir { commit: wanted, .. } => {
                Ok(raw.kind.file_type().is_none() && commit == *wanted)
            }
            InoKey::File { content, file_type, .. } => {
                if raw.kind.file_type() != Some(*file_type) {
                    return Ok(false);
                }
                if raw.tree == node.tree && raw.entry_index == node.entry_index {
                    return Ok(true);
                }
                Ok(slot_content(raw, trees)? == *content)
            }
        }
    }

    /// The key of the node in a slot, for a collisions record.
    fn key_of(&self, raw: &RawSlot, trees: &TreeSnapshot) -> Result<InoKey, SnapfsError> {
        let (view, commit) = self
            .origin(raw)
            .ok_or_else(|| damaged(format!("slot {} names no snapshot entry", raw.slot)))?;
        Ok(match raw.kind.file_type() {
            Some(file_type) => InoKey::File {
                owner: view.owner(),
                path: raw.path_hash,
                content: slot_content(raw, trees)?,
                file_type,
            },
            None => InoKey::Dir { owner: view.owner(), commit, path: raw.path_hash },
        })
    }

    fn lookup_locked(
        &self,
        inner: &mut Inner,
        natural: u64,
        node: &NewNode<'_>,
        trees: &TreeSnapshot,
    ) -> Result<u64, SnapfsError> {
        // A key that lost its natural number before keeps its
        // replacement, whether or not the other key is in the table now.
        let known = if inner.displaced.is_empty() {
            None
        } else {
            inner.displaced.get(&encode_key(node.key)).copied()
        };
        let ino = known.unwrap_or(natural);
        match self.probe(ino, node, trees)? {
            Probe::Counted => Ok(ino),
            Probe::Dead(slot) => {
                self.write_slot(inner, Some(slot), ino, node, known.is_some())?;
                Ok(ino)
            }
            Probe::Absent => {
                let slot = self.write_slot(inner, None, ino, node, known.is_some())?;
                if known.is_some() {
                    inner.replaced_slots.push(slot);
                }
                Ok(ino)
            }
            Probe::Other(_) if known.is_some() => {
                Err(damaged(format!("replacement id {ino:#x} is held by another key")))
            }
            Probe::Other(holder) => self.displace(inner, natural, &holder, node, trees),
        }
    }

    /// `node`'s natural number is held by another key: give it a
    /// replacement, the one it has if a slot of this table already holds
    /// one for it.
    fn displace(
        &self,
        inner: &mut Inner,
        natural: u64,
        holder: &RawSlot,
        node: &NewNode<'_>,
        trees: &TreeSnapshot,
    ) -> Result<u64, SnapfsError> {
        let words = self.mem.words();
        let encoded = encode_key(node.key);
        // A previous snapfs of this session may have replaced the key
        // without a durable table: the slot it issued then says so.
        for index in 0..inner.replaced_slots.len() {
            let Some(raw) = self.read_slot(words, inner.replaced_slots[index]) else { continue };
            if low_u32(raw.ino) != low_u32(natural)
                || raw.flags & FLAG_REPLACEMENT == 0
                || !self.same_key(&raw, node, trees)?
            {
                continue;
            }
            inner.displaced.insert(encoded, raw.ino);
            return match self.probe(raw.ino, node, trees)? {
                Probe::Counted => Ok(raw.ino),
                Probe::Dead(slot) => {
                    self.write_slot(inner, Some(slot), raw.ino, node, true)?;
                    Ok(raw.ino)
                }
                Probe::Absent | Probe::Other(_) => Err(damaged(format!(
                    "replacement id {:#x} changed under the insert lock",
                    raw.ino
                ))),
            };
        }

        let holder_key = self.key_of(holder, trees)?;
        let ino = loop {
            let serial = u32::try_from(words[H_REPLACEMENTS].fetch_add(1, ORDER))
                .map_err(|_| SnapfsError::NodeTableFull("replacement serials"))?;
            let candidate = hr_core::replacement_ino(serial, natural)
                .map_err(|_| SnapfsError::NodeTableFull("replacement serials"))?;
            if self.find(words, candidate).is_none() {
                break candidate;
            }
        };
        if let Some(file) = &mut inner.collisions {
            let mut record = [0u8; COLLISION_RECORD_LEN];
            record[..64].copy_from_slice(&encode_key(&holder_key));
            record[64..128].copy_from_slice(&encoded);
            record[128..136].copy_from_slice(&ino.to_le_bytes());
            let sum = durable::checksum64(&record[..136]);
            record[136..].copy_from_slice(&sum.to_le_bytes());
            // Durable before the id is used: both keys keep their ids
            // after a reboot (rare, off the hot path).
            file.append(&record)?;
        }
        // From here the key is displaced, whether or not a slot can be
        // written for it now: the record says so after a restart too.
        inner.displaced.insert(encoded, ino);
        let slot = self.write_slot(inner, None, ino, node, true)?;
        inner.replaced_slots.push(slot);
        self.count(Counter::SnapfsNodesReplaced);
        Ok(ino)
    }

    /// Write `node` under `ino` with a lookup count of one: into `revive`
    /// (a dead slot that holds this id), else into a dead slot from the
    /// free list, else into a new slot. The caller holds the insert lock.
    fn write_slot(
        &self,
        inner: &mut Inner,
        revive: Option<u32>,
        ino: u64,
        node: &NewNode<'_>,
        replaced: bool,
    ) -> Result<u32, SnapfsError> {
        let offset = self.slots_offset_words();
        let reused = match revive {
            Some(slot) => Some(slot),
            None => self.pop_free(),
        };
        let (slot, generation) = match reused {
            Some(slot) => {
                let words = self.mem.words();
                let base = offset + slot as usize * SLOT_WORDS;
                let slot_words = words
                    .get(base..base + SLOT_WORDS)
                    .ok_or_else(|| damaged("a free slot is outside the memory"))?;
                let old = slot_words[0].load(ORDER);
                let generation = generation_of_kind_word(slot_words[1].load(ORDER)).wrapping_add(1);
                if old != 0 && revive.is_none() {
                    // Readers of the old id stop matching here.
                    slot_words[0].store(0, ORDER);
                    self.index.load().remove(slot, old);
                    inner.replaced_slots.retain(|other| *other != slot);
                    self.count(Counter::SnapfsNodesReused);
                } else {
                    slot_words[0].store(0, ORDER);
                }
                (slot, generation)
            }
            None => {
                let used = self.mem.words()[H_SLOTS_USED].load(ORDER);
                let slot = u32::try_from(used)
                    .ok()
                    .filter(|slot| *slot < NO_INDEX - 1)
                    .ok_or(SnapfsError::NodeTableFull("slot numbers"))?;
                let needed = offset + (slot as usize + 1) * SLOT_WORDS;
                if self.mem.words().len() < needed {
                    let wanted = (self.mem.words().len() + GROW_WORDS)
                        .min(self.mem.reserved_words())
                        .max(needed);
                    self.mem
                        .grow(wanted)
                        .map_err(|_| SnapfsError::NodeTableFull("the reservation is used up"))?;
                }
                self.links.ensure(slot);
                (slot, 0)
            }
        };

        let words = self.mem.words();
        let base = offset + slot as usize * SLOT_WORDS;
        let slot_words =
            words.get(base..base + SLOT_WORDS).ok_or_else(|| damaged("the memory did not grow"))?;
        let mut flags = 0u8;
        if replaced {
            flags |= FLAG_REPLACEMENT;
        }
        if node.lfs {
            flags |= FLAG_LFS;
        }
        let tree = if node.kind == NodeKind::ViewDir { view_as_tree(node.view) } else { node.tree };
        let [tree0, tree1, tree2] = oid_words(&tree);
        let [path0, path1] = path_hash_words(&node.path_hash);
        let parent = node.parent.map_or(u64::from(NO_INDEX), |parent| {
            u64::from(parent.slot) | (u64::from(parent.generation) << 32)
        });
        slot_words[1].store(pack_kind_word(node.kind, flags, generation, node.snapshot), ORDER);
        slot_words[2].store(path0, ORDER);
        slot_words[3].store(path1, ORDER);
        slot_words[4].store(tree0, ORDER);
        slot_words[5].store(tree1, ORDER);
        slot_words[6].store(tree2 | (u64::from(node.entry_index) << 32), ORDER);
        slot_words[7].store(parent, ORDER);
        slot_words[8].store(pack_count(generation, 1), ORDER);
        slot_words[9].store(0, ORDER);
        // The id is the publish.
        slot_words[0].store(ino, ORDER);
        if reused.is_none() {
            words[H_SLOTS_USED].store(u64::from(slot) + 1, ORDER);
        }
        if revive.is_none() {
            self.index_insert(inner, slot, ino);
            self.count(Counter::SnapfsNodesIssued);
        }
        self.live.fetch_add(1, ORDER);
        Ok(slot)
    }

    /// Add a slot to the index, first replacing the index by a larger
    /// one when it is three quarters full.
    fn index_insert(&self, inner: &mut Inner, slot: u32, ino: u64) {
        let index = self.index.load_full();
        if (inner.index_filled + 1) * 4 <= index.capacity() * 3 {
            if index.insert(slot, ino) {
                inner.index_filled += 1;
            }
            return;
        }
        // Rebuild from the memory: every slot with an id, the new one
        // included, and no tombstone.
        let words = self.mem.words();
        let offset = self.slots_offset_words();
        let slots = u32::try_from(words[H_SLOTS_USED].load(ORDER)).unwrap_or(0);
        let rebuilt = Index::for_entries(slots as usize * 2);
        let mut filled = 0usize;
        for other in 0..slots {
            let held = slot_word(words, offset, other, 0).map_or(0, |word| word.load(ORDER));
            if held != 0 && rebuilt.insert(other, held) {
                filled += 1;
            }
        }
        inner.index_filled = filled;
        self.index.store(Arc::new(rebuilt));
    }

    /// Put a dead slot on the free list. Lock-free; a slot is listed at
    /// most once.
    fn push_free(&self, slot: u32) {
        let Some(link) = self.links.get(slot) else { return };
        if link.compare_exchange(LINK_UNLISTED, 1, ORDER, ORDER).is_err() {
            return;
        }
        let mut head = self.free_head.load(ORDER);
        loop {
            link.store(head + 1, ORDER);
            match self.free_head.compare_exchange_weak(head, slot + 1, ORDER, ORDER) {
                Ok(_) => return,
                Err(now) => head = now,
            }
        }
    }

    /// Take a dead slot from the free list. The caller holds the insert
    /// lock, so there is one taker at a time; a slot that was revived
    /// since it was listed is skipped.
    fn pop_free(&self) -> Option<u32> {
        let words = self.mem.words();
        let offset = self.slots_offset_words();
        loop {
            let head = self.free_head.load(ORDER);
            let slot = head.checked_sub(1)?;
            let link = self.links.get(slot)?;
            let next = link.load(ORDER).saturating_sub(1);
            if self.free_head.compare_exchange(head, next, ORDER, ORDER).is_err() {
                continue;
            }
            // Unlisted before it is judged: a FORGET that makes it dead
            // after this point lists it again.
            link.store(LINK_UNLISTED, ORDER);
            let free = slot_word(words, offset, slot, 0).is_some_and(|w| w.load(ORDER) == 0);
            let dead =
                slot_word(words, offset, slot, 8).is_some_and(|w| w.load(ORDER) & COUNT_MASK == 0);
            if free || dead {
                return Some(slot);
            }
        }
    }

    /// The kernel forgot `count` lookups of a node. A count that reaches
    /// zero makes the slot dead and reusable. Lock-free.
    pub fn forget(&self, ino: u64, count: u64) {
        if count == 0 {
            return;
        }
        let words = self.mem.words();
        let offset = self.slots_offset_words();
        for _ in 0..READ_RETRIES {
            let Some(raw) = self.find(words, ino) else { return };
            let Some(word) = slot_word(words, offset, raw.slot, 8) else { return };
            let mut current = word.load(ORDER);
            while count_generation(current) == raw.generation {
                let held = current & COUNT_MASK;
                if held == 0 {
                    return;
                }
                let left = held.saturating_sub(count);
                let next = pack_count(raw.generation, left);
                match word.compare_exchange_weak(current, next, ORDER, ORDER) {
                    Ok(_) => {
                        if left == 0 {
                            self.live.fetch_sub(1, ORDER);
                            self.push_free(raw.slot);
                            self.count(Counter::SnapfsNodesForgotten);
                        }
                        return;
                    }
                    Err(now) => current = now,
                }
            }
        }
    }

    /// The index of the snapshot entry of a commit in a view, appended on
    /// first sight. Fails with [`SnapfsError::NodeTableFull`] when the
    /// snapshot area is full. An entry that was invalidated is served
    /// again: the commit's trees are back.
    pub fn snapshot(&self, view: View, commit: &Oid, root_tree: &Oid) -> Result<u32, SnapfsError> {
        let mut inner = self.lock();
        let words = self.mem.words();
        if let Some(index) = inner.snapshots.get(&(view, *commit)).copied() {
            let entry = self.snapshot_entry(index).ok_or_else(|| damaged("snapshot entry"))?;
            if entry.root_tree != *root_tree {
                return Err(damaged(format!(
                    "commit {commit} has root tree {} in the table and {root_tree} in the store",
                    entry.root_tree
                )));
            }
            if !entry.served {
                let state = &words[HEADER_WORDS + index as usize * SNAPSHOT_WORDS + 1];
                state.store(u64::from(view.gid) | (SNAPSHOT_SERVED << 32), ORDER);
            }
            return Ok(index);
        }
        let used = words[H_SNAPSHOTS_USED].load(ORDER);
        let index = u32::try_from(used)
            .ok()
            .filter(|index| *index < self.snapshot_capacity)
            .ok_or(SnapfsError::NodeTableFull("the snapshot area"))?;
        let base = HEADER_WORDS + index as usize * SNAPSHOT_WORDS;
        let entry = words
            .get(base..base + SNAPSHOT_WORDS)
            .ok_or_else(|| damaged("the snapshot area is outside the memory"))?;
        let [commit0, commit1, commit2] = oid_words(commit);
        let [root0, root1, root2] = oid_words(root_tree);
        entry[0].store(u64::from(view.contract) | (u64::from(view.uid) << 32), ORDER);
        entry[1].store(u64::from(view.gid) | (SNAPSHOT_SERVED << 32), ORDER);
        entry[2].store(commit0, ORDER);
        entry[3].store(commit1, ORDER);
        entry[4].store(commit2, ORDER);
        entry[5].store(root0, ORDER);
        entry[6].store(root1, ORDER);
        entry[7].store(root2, ORDER);
        words[H_SNAPSHOTS_USED].store(u64::from(index) + 1, ORDER);
        inner.snapshots.insert((view, *commit), index);
        Ok(index)
    }

    /// The index of the snapshot entry of a commit in a view, if the
    /// table has one.
    #[must_use]
    pub fn find_snapshot(&self, view: View, commit: &Oid) -> Option<u32> {
        self.lock().snapshots.get(&(view, *commit)).copied()
    }

    fn snapshot_entry_within(&self, index: u32, used: u32) -> Option<SnapshotEntry> {
        if index >= used {
            return None;
        }
        let words = self.mem.words();
        let base = HEADER_WORDS + index as usize * SNAPSHOT_WORDS;
        let entry = words.get(base..base + SNAPSHOT_WORDS)?;
        let at = |word: usize| entry[word].load(ORDER);
        let (first, second) = (at(0), at(1));
        Some(SnapshotEntry {
            view: View { contract: low_u32(first), uid: high_u32(first), gid: low_u32(second) },
            commit: oid_from_words([at(2), at(3), at(4)]),
            root_tree: oid_from_words([at(5), at(6), at(7)]),
            served: u64::from(high_u32(second)) == SNAPSHOT_SERVED,
        })
    }

    /// The snapshot entry at an index. Lock-free.
    #[must_use]
    pub fn snapshot_entry(&self, index: u32) -> Option<SnapshotEntry> {
        let used = self.mem.words().get(H_SNAPSHOTS_USED)?.load(ORDER);
        self.snapshot_entry_within(index, u32::try_from(used).ok()?)
    }

    /// Mark a snapshot entry invalidated: its commit directory was
    /// dropped from the kernel. Nodes issued under it keep resolving.
    pub fn invalidate_snapshot(&self, index: u32) {
        let _inner = self.lock();
        if let Some(entry) = self.snapshot_entry(index) {
            let state = &self.mem.words()[HEADER_WORDS + index as usize * SNAPSHOT_WORDS + 1];
            state.store(u64::from(entry.view.gid) | (SNAPSHOT_INVALIDATED << 32), ORDER);
        }
    }

    /// The directory a node was first looked up in, when the hint still
    /// holds (see the module documentation). For a file, the returned
    /// node's `tree` is the file's `tree`.
    #[must_use]
    pub fn parent_of(&self, node: &Node) -> Option<Node> {
        let words = self.mem.words();
        let raw = self.read_slot(words, node.at.slot)?;
        if raw.ino != node.ino || raw.generation != node.at.generation || raw.parent == NO_INDEX {
            return None;
        }
        let parent = self.read_slot(words, raw.parent)?;
        if parent.generation != raw.parent_generation || !parent.kind.lists_entries() {
            return None;
        }
        if node.kind.has_content() && parent.tree != node.tree {
            return None;
        }
        self.resolve(&parent)
    }

    /// The node of a view directory, if the kernel holds one.
    #[must_use]
    pub fn view_dir(&self, view: View) -> Option<Node> {
        let is_view = |node: &Node| node.kind == NodeKind::ViewDir && node.view == view;
        if let Some(node) = self.get(view_dir_key(view).natural_ino()).filter(is_view) {
            return Some(node);
        }
        // Displaced by a collision: one of the few replaced slots.
        let inner = self.lock();
        let words = self.mem.words();
        inner
            .replaced_slots
            .iter()
            .filter_map(|slot| self.resolve(&self.read_slot(words, *slot)?))
            .find(is_view)
    }

    /// Number of live nodes: slots with a lookup count above zero. The
    /// gauge `snapfs.nodes`.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.live.load(ORDER)
    }

    /// Whether the table holds no live node.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of dead slots waiting for reuse: every published slot the
    /// kernel does not hold. The gauge `snapfs.nodes.dead`.
    #[must_use]
    pub fn dead(&self) -> u64 {
        let used = self.mem.words().get(H_SLOTS_USED).map_or(0, |word| word.load(ORDER));
        used.saturating_sub(self.len())
    }

    /// Bytes of the memory in use. The gauge `snapfs.nodes.table_bytes`.
    #[must_use]
    pub fn table_bytes(&self) -> u64 {
        self.mem.words().len() as u64 * 8
    }

    /// Bytes of the reservation. The gauge `snapfs.nodes.reserve_bytes`.
    #[must_use]
    pub fn reserve_bytes(&self) -> u64 {
        self.mem.reserved_words() as u64 * 8
    }

    /// The tree oid of every live slot and the root tree of every served
    /// snapshot entry: what collection must keep. Sorted, each once.
    #[must_use]
    pub fn referenced_trees(&self) -> Vec<Oid> {
        // Under the insert lock: no slot is issued or revived while the
        // list is taken, so a tree that is not on it is referenced by no
        // node the kernel holds.
        let _inner = self.lock();
        let words = self.mem.words();
        let offset = self.slots_offset_words();
        let slots = u32::try_from(words[H_SLOTS_USED].load(ORDER)).unwrap_or(0);
        let mut trees = Vec::new();
        for slot in 0..slots {
            let live = slot_word(words, offset, slot, 8)
                .is_some_and(|word| word.load(ORDER) & COUNT_MASK != 0);
            if !live {
                continue;
            }
            if let Some(raw) = self.read_slot(words, slot)
                && !matches!(raw.kind, NodeKind::ViewDir | NodeKind::Gitlink)
            {
                trees.push(raw.tree);
            }
        }
        let snapshots = u32::try_from(words[H_SNAPSHOTS_USED].load(ORDER)).unwrap_or(0);
        for index in 0..snapshots {
            if let Some(entry) = self.snapshot_entry_within(index, snapshots).filter(|e| e.served) {
                trees.push(entry.root_tree);
            }
        }
        trees.sort_unstable();
        trees.dedup();
        trees
    }

    /// Restore the durable collisions table at `path` (`store/collisions`)
    /// and keep it open: every key it names keeps its replacement id, and
    /// every collision found from now on is appended and synced before
    /// its id is used. Creates the file when it is absent. A torn last
    /// record is dropped; damage before the end is refused. Returns the
    /// number of records.
    pub fn attach_collisions(&self, path: &Path) -> Result<usize, SnapfsError> {
        let io = |op: &'static str| {
            let path = path.to_path_buf();
            move |source: std::io::Error| SnapfsError::from(DurableError::Io { op, path, source })
        };
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(io("open"))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(io("read"))?;
        if bytes.is_empty() {
            let header = COLLISIONS_FILE.header(COLLISIONS_HEADER_LEN);
            file.write_all(&header).map_err(io("write"))?;
            file.sync_all().map_err(io("sync"))?;
            if let Some(parent) = path.parent() {
                File::open(parent)
                    .and_then(|dir| dir.sync_all())
                    .map_err(io("sync directory of"))?;
            }
            bytes.extend_from_slice(&header);
        }
        let start = COLLISIONS_FILE.check(&bytes)?;
        let records = &bytes[start..];
        let whole = records.len() / COLLISION_RECORD_LEN;
        let mut found: Vec<([u8; ENCODED_KEY_LEN], u64)> = Vec::with_capacity(whole);
        let mut good = whole;
        let (records, _) = records.as_chunks::<COLLISION_RECORD_LEN>();
        for (index, record) in records.iter().enumerate() {
            let word = |at: usize| {
                let mut part = [0u8; 8];
                part.copy_from_slice(&record[at..at + 8]);
                u64::from_le_bytes(part)
            };
            let ino = word(128);
            let sound = word(136) == durable::checksum64(&record[..136])
                && InoClass::of(ino) == Some(InoClass::Replacement);
            if !sound {
                if index + 1 == whole {
                    // The last append was cut: its id was never used.
                    good = index;
                    break;
                }
                return Err(DurableError::Damaged {
                    kind: COLLISIONS_FILE.name,
                    what: "a record before the last fails its checksum",
                }
                .into());
            }
            let mut key = [0u8; ENCODED_KEY_LEN];
            key.copy_from_slice(&record[64..128]);
            found.push((key, ino));
        }
        let end = (start + good * COLLISION_RECORD_LEN) as u64;
        if end != bytes.len() as u64 {
            file.set_len(end).map_err(io("truncate"))?;
            file.sync_all().map_err(io("sync"))?;
        }
        file.seek(SeekFrom::Start(end)).map_err(io("seek in"))?;

        let mut inner = self.lock();
        let serials = &self.mem.words()[H_REPLACEMENTS];
        for (key, ino) in &found {
            inner.displaced.insert(*key, *ino);
            serials.fetch_max(u64::from(replacement_serial(*ino)) + 1, ORDER);
        }
        inner.collisions = Some(CollisionsFile { file, path: path.to_path_buf() });
        Ok(found.len())
    }
}

/// The content of the file in a slot, read from its tree entry.
fn slot_content(raw: &RawSlot, trees: &TreeSnapshot) -> Result<ContentId, SnapfsError> {
    let entry = trees
        .get(&raw.tree)?
        .entry(raw.entry_index as usize)
        .map_err(|error| damaged(format!("slot {} names no tree entry: {error}", raw.slot)))?;
    entry
        .content_id()
        .ok_or_else(|| damaged(format!("slot {} is a file and its tree entry is not", raw.slot)))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use hr_core::{Mode, TreeEntry};
    use hr_fuse::{FuseError, HeapMem};
    use hr_store::{RecordBuilder, TreeStore, TreeView, content_id_of};

    use super::*;

    const VIEW: View = View { contract: hr_core::STAT_CONTRACT_VERSION, uid: 1000, gid: 1001 };

    /// Memory that outlives the table over it, as the holder's memfd does.
    #[derive(Debug, Clone)]
    struct Shared(Arc<HeapMem>);

    impl NodeMem for Shared {
        fn words(&self) -> &[AtomicU64] {
            self.0.words()
        }

        fn grow(&self, words: usize) -> Result<(), FuseError> {
            self.0.grow(words)
        }

        fn reserved_words(&self) -> usize {
            self.0.reserved_words()
        }
    }

    /// Room for the header, 16 snapshot entries and `slots` slots.
    fn memory(slots: usize) -> Arc<HeapMem> {
        Arc::new(HeapMem::new(HEADER_WORDS + 16 * SNAPSHOT_WORDS + slots * SLOT_WORDS))
    }

    fn open_table(mem: &Arc<HeapMem>) -> NodeTable {
        NodeTable::open(Box::new(Shared(Arc::clone(mem))), 7, 16).unwrap()
    }

    fn oid(byte: u8) -> Oid {
        Oid::from_bytes([byte; 20])
    }

    /// An empty tree store: enough for keys that need no tree entry.
    struct Stores {
        dir: std::path::PathBuf,
        trees: TreeStore,
    }

    impl Stores {
        fn new(name: &str) -> Stores {
            let dir =
                std::env::temp_dir().join(format!("hr-snapfs-node-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Stores { trees: TreeStore::open(&dir.join("trees")).unwrap(), dir }
        }

        /// Store the tree with these files and return its oid.
        fn tree(&self, files: &[(&str, &[u8])]) -> Oid {
            let mut builder = RecordBuilder::new();
            let entries: Vec<TreeEntry> = files
                .iter()
                .map(|(name, content)| {
                    let id = content_id_of(&ContentId::Blob(Oid::ZERO), content);
                    let ContentId::Blob(blob) = id else { unreachable!("a blob id") };
                    let size = content.len() as u64;
                    TreeEntry::new(name.as_bytes(), Mode::Regular, blob, size, None).unwrap()
                })
                .collect();
            for entry in &entries {
                builder.push(&entry.as_ref()).unwrap();
            }
            let record = builder.finish(&Oid::ZERO).unwrap();
            let tree = TreeView::parse(record).unwrap().git_tree_oid().unwrap();
            let mut batch = self.trees.batch().unwrap();
            batch.add_entries(&tree, entries.iter().map(TreeEntry::as_ref)).unwrap();
            batch.commit().unwrap();
            tree
        }
    }

    impl Drop for Stores {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A directory of a commit at a path: its key and what to issue.
    struct Dir {
        key: InoKey,
        snapshot: u32,
        tree: Oid,
        path: PathHash,
        parent: Option<SlotRef>,
    }

    impl Dir {
        fn new(table: &NodeTable, commit: Oid, path: &[u8]) -> Dir {
            let snapshot = table.snapshot(VIEW, &commit, &oid(0xaa)).unwrap();
            let path = PathHash::of_path(path);
            Dir {
                key: InoKey::Dir { owner: VIEW.owner(), commit, path },
                snapshot,
                tree: oid(0xbb),
                path,
                parent: None,
            }
        }

        fn node(&self) -> NewNode<'_> {
            NewNode {
                key: &self.key,
                kind: NodeKind::Directory,
                lfs: false,
                view: VIEW,
                snapshot: self.snapshot,
                tree: self.tree,
                entry_index: 0,
                path_hash: self.path,
                parent: self.parent,
            }
        }
    }

    /// A file of `tree` at position `index`, at a path, with a content.
    struct FileNode {
        key: InoKey,
        snapshot: u32,
        tree: Oid,
        index: u32,
        parent: Option<SlotRef>,
    }

    impl FileNode {
        fn new(snapshot: u32, tree: Oid, index: u32, path: &[u8], content: &[u8]) -> FileNode {
            FileNode {
                key: InoKey::File {
                    owner: VIEW.owner(),
                    path: PathHash::of_path(path),
                    content: content_id_of(&ContentId::Blob(Oid::ZERO), content),
                    file_type: FileType::Regular,
                },
                snapshot,
                tree,
                index,
                parent: None,
            }
        }

        fn node(&self) -> NewNode<'_> {
            let InoKey::File { path, .. } = &self.key else { unreachable!("a file key") };
            NewNode {
                key: &self.key,
                kind: NodeKind::Regular,
                lfs: false,
                view: VIEW,
                snapshot: self.snapshot,
                tree: self.tree,
                entry_index: self.index,
                path_hash: *path,
                parent: self.parent,
            }
        }
    }

    #[test]
    fn the_layout_is_whole_words_and_the_root_id_is_the_kernels() {
        assert_eq!((HEADER_WORDS * 8, SLOT_WORDS * 8, SNAPSHOT_WORDS * 8), (4096, 80, 64));
        // hr-fuse does not link hr-core; the two constants must agree.
        assert_eq!(hr_fuse::abi::ROOT_ID, hr_core::ino::FUSE_ROOT_INO);
        assert_eq!(durable::HEADER_LEN, COLLISIONS_HEADER_LEN as usize);
        let table = NodeTable::open(Box::new(HeapMem::new(4096)), 7, 16).unwrap();
        assert_eq!(table.slots_offset_words(), 512 + 16 * 8);
        assert_eq!((table.session(), table.reserve_bytes()), (7, 4096 * 8));
        // Formatted: the header and the snapshot area are in use, no slot.
        assert_eq!(table.table_bytes(), (512 + 16 * 8) * 8);
        assert!(table.is_empty() && table.get(1 << 60).is_none());
        assert_eq!((table.len(), table.dead()), (0, 0));
    }

    #[test]
    fn the_memory_holds_what_the_layout_says() {
        let stores = Stores::new("layout");
        let trees = stores.trees.snapshot();
        let mem = memory(8);
        let table = open_table(&mem);
        let counting = |from: u8| Oid::from_slice(&(from..from + 20).collect::<Vec<u8>>()).unwrap();
        let commit = counting(0x10);
        let root = counting(0x40);
        let snapshot = table.snapshot(VIEW, &commit, &root).unwrap();
        let dir = Dir {
            key: InoKey::Dir { owner: VIEW.owner(), commit, path: PathHash::ROOT },
            snapshot,
            tree: root,
            path: PathHash::ROOT,
            parent: None,
        };
        let dir_ino = table.lookup(&dir.node(), &trees).unwrap();
        let tree = counting(0x70);
        let mut file = FileNode::new(snapshot, tree, 5, b"a/file", b"content");
        file.parent = table.get(dir_ino).map(|node| node.at);
        let mut new = file.node();
        new.lfs = true;
        let file_ino = table.lookup(&new, &trees).unwrap();
        table.lookup(&new, &trees).unwrap();

        let words: Vec<u64> = mem.words().iter().map(|word| word.load(ORDER)).collect();
        // The header.
        assert_eq!(words[0].to_le_bytes(), *b"HRNODES\0");
        assert_eq!(words[1], 1);
        assert_eq!(words[2], 10 | (512 << 32));
        assert_eq!((words[3], words[4], words[5], words[6], words[7]), (2, 1, 7, 16, 0));
        assert!(words[8..512].iter().all(|word| *word == 0));
        // The snapshot entry.
        let entry = &words[512..520];
        assert_eq!(entry[0], 1 | (1000 << 32));
        assert_eq!(entry[1], 1001 | (1 << 32));
        let bytes: Vec<u8> = entry[2..8].iter().flat_map(|word| word.to_le_bytes()).collect();
        assert_eq!(&bytes[..20], commit.as_bytes());
        assert_eq!(&bytes[24..44], root.as_bytes());
        assert_eq!((&bytes[20..24], &bytes[44..48]), (&[0u8; 4][..], &[0u8; 4][..]));
        // The directory's slot, then the file's.
        let first = 512 + 16 * 8;
        let slot = &words[first..first + 10];
        assert_eq!(slot[0], dir_ino);
        assert_eq!(slot[1], 4);
        assert_eq!((slot[2], slot[3]), (0, 0));
        assert_eq!(slot[7], 0xffff_ffff);
        assert_eq!((slot[8], slot[9]), (1, 0));
        let slot = &words[first + 10..first + 20];
        assert_eq!(slot[0], file_ino);
        // Kind 1, the LFS flag, generation 0, snapshot 0.
        assert_eq!(slot[1], 1 | (2 << 8));
        let bytes: Vec<u8> = slot[2..7].iter().flat_map(|word| word.to_le_bytes()).collect();
        assert_eq!(&bytes[..16], PathHash::of_path(b"a/file").as_bytes());
        assert_eq!(&bytes[16..36], tree.as_bytes());
        assert_eq!(&bytes[36..40], &5u32.to_le_bytes());
        // The parent: slot 0, generation 0. Two lookups, generation 0.
        assert_eq!((slot[7], slot[8], slot[9]), (0, 2, 0));

        // A view directory keeps its view where a tree would be.
        let key = view_dir_key(VIEW);
        let mut view = dir.node();
        (view.key, view.kind, view.snapshot) = (&key, NodeKind::ViewDir, NO_INDEX);
        let view_ino = table.lookup(&view, &trees).unwrap();
        let slot: Vec<u64> =
            mem.words()[first + 20..first + 30].iter().map(|word| word.load(ORDER)).collect();
        assert_eq!((slot[0], slot[1]), (view_ino, 7 | (0xffff_ffff << 32)));
        assert_eq!((slot[4], slot[5], slot[6]), (1 | (1000 << 32), 1001, 0));
        let node = table.get(view_ino).unwrap();
        assert_eq!((node.view, node.commit, node.tree), (VIEW, Oid::ZERO, Oid::ZERO));
        assert_eq!(table.view_dir(VIEW), Some(node));
        assert_eq!(table.view_dir(View { uid: 5, ..VIEW }), None);
    }

    #[test]
    fn a_table_is_formatted_once_and_adopted_or_refused() {
        let stores = Stores::new("adopt");
        let trees = stores.trees.snapshot();
        let mem = memory(8);
        let first = open_table(&mem);
        let dir = Dir::new(&first, oid(1), b"src");
        let ino = first.lookup(&dir.node(), &trees).unwrap();
        first.lookup(&dir.node(), &trees).unwrap();
        let other = Dir::new(&first, oid(2), b"src");
        let gone = first.lookup(&other.node(), &trees).unwrap();
        first.forget(gone, 1);
        let node = first.get(ino).unwrap();
        drop(first);

        // The next snapfs finds every node, with its count, and the
        // snapshot entries; the capacity is the one the table was
        // formatted with, whatever the caller says now.
        let second = NodeTable::open(Box::new(Shared(Arc::clone(&mem))), 7, 999).unwrap();
        assert_eq!(second.slots_offset_words(), 512 + 16 * 8);
        assert_eq!((second.len(), second.dead()), (1, 1));
        assert_eq!(second.get(ino), Some(node));
        assert_eq!(second.get(gone), None);
        assert_eq!(second.find_snapshot(VIEW, &oid(2)), Some(1));
        assert_eq!(second.snapshot(VIEW, &oid(1), &oid(0xaa)).unwrap(), 0);
        second.forget(ino, 1);
        assert_eq!(second.len(), 1);
        second.forget(ino, 1);
        assert_eq!((second.len(), second.dead()), (0, 2));
        drop(second);

        // Another session's table is not this session's.
        let refused = NodeTable::open(Box::new(Shared(Arc::clone(&mem))), 8, 16).unwrap_err();
        assert!(matches!(&refused, SnapfsError::NodeTable(what) if what.contains("session 7")));
        // A newer minor version is read; another major version is not.
        let version = &mem.words()[H_VERSION];
        version.store(1 | (9 << 32), ORDER);
        assert!(NodeTable::open(Box::new(Shared(Arc::clone(&mem))), 7, 16).is_ok());
        version.store(2, ORDER);
        let refused = NodeTable::open(Box::new(Shared(Arc::clone(&mem))), 7, 16).unwrap_err();
        assert!(matches!(&refused, SnapfsError::NodeTable(what) if what.contains("version 2.0")));
        version.store(1, ORDER);
        // Another slot size, another magic, more slots than memory.
        for (word, value) in [(H_SHAPE, 12 | (512 << 32)), (H_MAGIC, 5), (H_SLOTS_USED, 9)] {
            let cell = &mem.words()[word];
            let good = cell.swap(value, ORDER);
            assert!(NodeTable::open(Box::new(Shared(Arc::clone(&mem))), 7, 16).is_err(), "{word}");
            cell.store(good, ORDER);
        }
        // A slot with an unknown kind, and one id in two slots.
        let base = 512 + 16 * 8;
        let kind = &mem.words()[base + 1];
        let good = kind.swap(9, ORDER);
        assert!(NodeTable::open(Box::new(Shared(Arc::clone(&mem))), 7, 16).is_err());
        kind.store(good, ORDER);
        let twin = &mem.words()[base + 10];
        let good = twin.swap(ino, ORDER);
        assert!(NodeTable::open(Box::new(Shared(Arc::clone(&mem))), 7, 16).is_err());
        twin.store(good, ORDER);
        assert!(NodeTable::open(Box::new(Shared(Arc::clone(&mem))), 7, 16).is_ok());

        // Memory too small for a header, a snapshot area and one slot.
        let small = HeapMem::new(HEADER_WORDS + 16 * SNAPSHOT_WORDS + SLOT_WORDS - 1);
        let refused = NodeTable::open(Box::new(small), 7, 16).unwrap_err();
        assert!(matches!(refused, SnapfsError::NodeTableFull(_)));
    }

    #[test]
    fn a_slot_a_crash_left_half_written_is_never_read() {
        let stores = Stores::new("crash");
        let trees = stores.trees.snapshot();
        let mem = memory(8);
        let first = open_table(&mem);
        let dir = Dir::new(&first, oid(1), b"a");
        let held = first.lookup(&dir.node(), &trees).unwrap();
        let other = Dir::new(&first, oid(1), b"b");
        let reused = first.lookup(&other.node(), &trees).unwrap();
        drop(first);
        let base = 512 + 16 * 8;
        let words = mem.words();
        // A reuse that stopped after it cleared the id of slot 1.
        words[base + 10].store(0, ORDER);
        // An append that wrote slot 2 whole and did not publish it.
        for word in 0..SLOT_WORDS {
            let copy = words[base + word].load(ORDER);
            words[base + 20 + word].store(copy, ORDER);
        }
        words[base + 20].store(held + 1, ORDER);

        let second = open_table(&mem);
        assert_eq!((second.len(), second.dead()), (1, 1));
        assert!(second.get(held).is_some());
        assert_eq!((second.get(reused), second.get(held + 1)), (None, None));
        // The cleared slot is the first to be issued again, and the
        // unpublished one is overwritten by the next new slot.
        let third = Dir::new(&second, oid(1), b"c");
        let ino = second.lookup(&third.node(), &trees).unwrap();
        assert_eq!(second.get(ino).unwrap().at, SlotRef { slot: 1, generation: 1 });
        let fourth = Dir::new(&second, oid(1), b"d");
        let ino = second.lookup(&fourth.node(), &trees).unwrap();
        assert_eq!(second.get(ino).unwrap().at, SlotRef { slot: 2, generation: 0 });
        assert_eq!((second.len(), second.dead()), (3, 0));
        assert_eq!(second.get(held + 1), None);
    }

    #[test]
    fn a_count_follows_lookups_and_forgets() {
        let stores = Stores::new("counts");
        let trees = stores.trees.snapshot();
        let table = open_table(&memory(8));
        let dir = Dir::new(&table, oid(1), b"src");
        let ino = dir.key.natural_ino();
        for _ in 0..3 {
            assert_eq!(table.lookup(&dir.node(), &trees).unwrap(), ino);
        }
        assert_eq!(table.len(), 1);
        table.forget(ino, 2);
        assert!(table.get(ino).is_some());
        // The kernel never forgets more than it looked up; if it did,
        // the count stops at zero.
        table.forget(ino, 5);
        assert_eq!((table.get(ino), table.len(), table.dead()), (None, 0, 1));
        table.forget(ino, 1);
        table.forget(ino, 0);
        table.forget(12345, 1);
        assert_eq!((table.len(), table.dead()), (0, 1));
        // A number outside the natural ranges is not looked up at all.
        assert!(table.lookup_at(1 << 59, &dir.node(), &trees).is_err());
        assert!(table.lookup_at(1, &dir.node(), &trees).is_err());
    }

    #[test]
    fn a_dead_slot_is_revived_or_reused_and_a_stale_parent_hint_is_absent() {
        let stores = Stores::new("reuse");
        let trees = stores.trees.snapshot();
        let table = open_table(&memory(8));
        let counters = Arc::new(Counters::new());
        table.count_into(Arc::clone(&counters));
        let root = Dir::new(&table, oid(1), b"");
        let root_ino = table.lookup(&root.node(), &trees).unwrap();
        let mut dir = Dir::new(&table, oid(1), b"src");
        dir.parent = table.get(root_ino).map(|node| node.at);
        let dir_ino = table.lookup(&dir.node(), &trees).unwrap();
        let dir_node = table.get(dir_ino).unwrap();
        // A file listed by `src`'s tree, and one whose hint names a
        // directory with another tree.
        let mut file = FileNode::new(dir.snapshot, dir.tree, 0, b"src/a", b"a");
        file.parent = Some(dir_node.at);
        let file_ino = table.lookup(&file.node(), &trees).unwrap();
        let mut stray = FileNode::new(dir.snapshot, oid(0xcc), 0, b"src/b", b"b");
        stray.parent = Some(dir_node.at);
        let stray_ino = table.lookup(&stray.node(), &trees).unwrap();

        let file_node = table.get(file_ino).unwrap();
        assert_eq!(table.parent_of(&file_node), Some(dir_node));
        assert_eq!(table.parent_of(&dir_node).map(|node| node.ino), Some(root_ino));
        assert_eq!(table.parent_of(&table.get(root_ino).unwrap()), None);
        assert_eq!(table.parent_of(&table.get(stray_ino).unwrap()), None);

        // The kernel forgets the directory and keeps the file. A LOOKUP
        // of the directory revives its slot under the same id: a new
        // generation, written afresh, so the file's old hint is absent.
        table.forget(dir_ino, 1);
        assert_eq!(table.get(dir_ino), None);
        assert_eq!((table.len(), table.dead()), (3, 1));
        dir.tree = oid(0xdd);
        assert_eq!(table.lookup(&dir.node(), &trees).unwrap(), dir_ino);
        let revived = table.get(dir_ino).unwrap();
        assert_eq!(revived.at, SlotRef { slot: dir_node.at.slot, generation: 1 });
        assert_eq!(revived.tree, oid(0xdd));
        assert_eq!(table.parent_of(&file_node), None);
        assert_eq!((table.len(), table.dead()), (4, 0));

        // Forgotten again, its slot goes to the next new node, which is
        // not the file's parent either; the old id is stale.
        table.forget(dir_ino, 1);
        let other = Dir::new(&table, oid(1), b"other");
        let other_ino = table.lookup(&other.node(), &trees).unwrap();
        let other_node = table.get(other_ino).unwrap();
        assert_eq!(other_node.at, SlotRef { slot: dir_node.at.slot, generation: 2 });
        assert_eq!((table.get(dir_ino), table.parent_of(&file_node)), (None, None));
        // A node read before its slot was reused has no parent either.
        assert_eq!(table.parent_of(&revived), None);
        assert_eq!((table.len(), table.dead()), (4, 0));
        assert_eq!(counters.get(Counter::SnapfsNodesIssued), 5);
        assert_eq!(counters.get(Counter::SnapfsNodesReused), 1);
        assert_eq!(counters.get(Counter::SnapfsNodesForgotten), 2);

        // The trees collection must keep: those of live slots and the
        // served root, each once.
        let mut expected = vec![oid(0xaa), oid(0xbb), oid(0xcc)];
        expected.sort_unstable();
        assert_eq!(table.referenced_trees(), expected);
    }

    #[test]
    fn the_snapshot_area_is_written_once_per_commit_and_view() {
        let mem = memory(2);
        let table = NodeTable::open(Box::new(Shared(Arc::clone(&mem))), 7, 3).unwrap();
        let other = View { gid: 5, ..VIEW };
        assert_eq!(table.snapshot(VIEW, &oid(1), &oid(0xa1)).unwrap(), 0);
        assert_eq!(table.snapshot(VIEW, &oid(2), &oid(0xa2)).unwrap(), 1);
        assert_eq!(table.snapshot(other, &oid(1), &oid(0xa1)).unwrap(), 2);
        assert_eq!(table.snapshot(VIEW, &oid(1), &oid(0xa1)).unwrap(), 0);
        let entry = table.snapshot_entry(2).unwrap();
        let expected =
            SnapshotEntry { view: other, commit: oid(1), root_tree: oid(0xa1), served: true };
        assert_eq!(entry, expected);
        assert_eq!((table.snapshot_entry(3), table.find_snapshot(other, &oid(2))), (None, None));
        // A commit has one root tree.
        assert!(matches!(
            table.snapshot(VIEW, &oid(1), &oid(0xff)),
            Err(SnapfsError::NodeTable(_))
        ));
        // The area is fixed at format: a fourth commit is refused.
        assert!(matches!(
            table.snapshot(VIEW, &oid(3), &oid(0xa3)),
            Err(SnapfsError::NodeTableFull(_))
        ));
        // Invalidated, and served again when its trees are back.
        table.invalidate_snapshot(1);
        table.invalidate_snapshot(99);
        assert!(!table.snapshot_entry(1).unwrap().served);
        assert_eq!(table.referenced_trees(), [oid(0xa1)]);
        drop(table);
        let table = NodeTable::open(Box::new(Shared(Arc::clone(&mem))), 7, 3).unwrap();
        assert!(!table.snapshot_entry(1).unwrap().served);
        assert_eq!(table.snapshot(VIEW, &oid(2), &oid(0xa2)).unwrap(), 1);
        assert!(table.snapshot_entry(1).unwrap().served);
        assert_eq!(table.snapshot_entry(1).unwrap().view, VIEW);
    }

    #[test]
    fn a_file_found_through_another_tree_is_the_same_node_if_its_content_is() {
        let stores = Stores::new("content");
        // Two trees list `a` with one content; a third with another.
        let alone = stores.tree(&[("a", b"one")]);
        let beside = stores.tree(&[("a", b"one"), ("b", b"two")]);
        let changed = stores.tree(&[("a", b"other")]);
        let trees = stores.trees.snapshot();
        let table = open_table(&memory(8));
        let snapshot = table.snapshot(VIEW, &oid(1), &alone).unwrap();
        let first = FileNode::new(snapshot, alone, 0, b"a", b"one");
        let ino = table.lookup(&first.node(), &trees).unwrap();
        assert_eq!(ino, first.key.natural_ino());
        // Another commit's tree, the same file: no new node, and the
        // slot keeps the tree it was issued through.
        let again = FileNode::new(snapshot, beside, 0, b"a", b"one");
        assert_eq!(table.lookup(&again.node(), &trees).unwrap(), ino);
        assert_eq!((table.len(), table.get(ino).unwrap().tree), (1, alone));
        // The same path and type with another content, made to hash to
        // the same number: another node, with a replacement id.
        let other = FileNode::new(snapshot, changed, 0, b"a", b"other");
        let replaced = table.lookup_at(ino, &other.node(), &trees).unwrap();
        assert_eq!(replaced, hr_core::replacement_ino(0, ino).unwrap());
        assert_eq!(table.len(), 2);
        let node = table.get(replaced).unwrap();
        assert!(node.replaced && node.tree == changed && !table.get(ino).unwrap().replaced);
        // An executable at the same path with the same content is not
        // the regular file.
        let mut exec = FileNode::new(snapshot, alone, 0, b"a", b"one");
        let InoKey::File { file_type, .. } = &mut exec.key else { unreachable!("a file key") };
        *file_type = FileType::Executable;
        let mut new = exec.node();
        new.kind = NodeKind::Executable;
        let third = table.lookup_at(ino, &new, &trees).unwrap();
        assert_eq!(third, hr_core::replacement_ino(1, ino).unwrap());

        // A slot whose tree the store lacks cannot be compared: the
        // lookup fails closed instead of guessing.
        let lost = FileNode::new(snapshot, oid(0x99), 0, b"lost", b"x");
        let lost_ino = table.lookup(&lost.node(), &trees).unwrap();
        let through = FileNode::new(snapshot, beside, 1, b"lost", b"x");
        let failed = table.lookup(&through.node(), &trees).unwrap_err();
        assert!(matches!(failed, SnapfsError::Store(error) if error.is_missing()));
        assert!(table.get(lost_ino).is_some());
    }

    #[test]
    fn a_collision_is_detected_recorded_and_kept() {
        let stores = Stores::new("collision");
        let trees = stores.trees.snapshot();
        let path = stores.dir.join("collisions");
        let mem = memory(16);
        let first = open_table(&mem);
        assert_eq!(first.attach_collisions(&path).unwrap(), 0);
        let counters = Arc::new(Counters::new());
        first.count_into(Arc::clone(&counters));

        // Three directories that hash, by decree, to one number.
        let holder = Dir::new(&first, oid(1), b"src");
        let second = Dir::new(&first, oid(2), b"src");
        let third = Dir::new(&first, oid(3), b"lib");
        let natural = holder.key.natural_ino();
        assert_eq!(first.lookup(&holder.node(), &trees).unwrap(), natural);
        let replaced = first.lookup_at(natural, &second.node(), &trees).unwrap();
        assert_eq!(replaced, hr_core::replacement_ino(0, natural).unwrap());
        assert_eq!(InoClass::of(replaced), Some(InoClass::Replacement));
        // The same key again: the same replacement, counted on its slot.
        assert_eq!(first.lookup_at(natural, &second.node(), &trees).unwrap(), replaced);
        assert_eq!(first.len(), 2);
        let also = first.lookup_at(natural, &third.node(), &trees).unwrap();
        assert_eq!(also, hr_core::replacement_ino(1, natural).unwrap());
        assert_eq!(counters.get(Counter::SnapfsNodesReplaced), 2);
        // Each id resolves to its own key.
        let commits: Vec<Oid> =
            [natural, replaced, also].iter().map(|ino| first.get(*ino).unwrap().commit).collect();
        assert_eq!(commits, [oid(1), oid(2), oid(3)]);
        assert!(first.get(replaced).unwrap().replaced && !first.get(natural).unwrap().replaced);

        // The holder is forgotten and its slot reused: the displaced
        // keys keep their replacements, and the holder its number.
        first.forget(natural, 1);
        first.forget(replaced, 2);
        let filler = Dir::new(&first, oid(4), b"filler");
        first.lookup(&filler.node(), &trees).unwrap();
        first.lookup(&filler.node(), &trees).unwrap();
        assert_eq!(first.lookup_at(natural, &second.node(), &trees).unwrap(), replaced);
        assert_eq!(first.lookup(&holder.node(), &trees).unwrap(), natural);
        drop(first);

        // The records: one per displaced key, 144 bytes each.
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 32 + 2 * COLLISION_RECORD_LEN);
        assert_eq!(COLLISIONS_FILE.check(&bytes).unwrap(), 32);
        let record = &bytes[32..32 + COLLISION_RECORD_LEN];
        assert_eq!(&record[..64], &encode_key(&holder.key));
        assert_eq!(&record[64..128], &encode_key(&second.key));
        assert_eq!(record[128..136], replaced.to_le_bytes());
        assert_eq!(record[136..], durable::checksum64(&record[..136]).to_le_bytes());

        // A restart over the same memory with no durable table at all:
        // the slot of a replacement says whose it is.
        let again = open_table(&mem);
        assert_eq!(again.lookup_at(natural, &third.node(), &trees).unwrap(), also);
        assert_eq!(again.lookup_at(natural, &second.node(), &trees).unwrap(), replaced);
        // A fourth key gets the next serial, not one in use.
        let fourth = Dir::new(&again, oid(5), b"src");
        let next = again.lookup_at(natural, &fourth.node(), &trees).unwrap();
        assert_eq!(next, hr_core::replacement_ino(2, natural).unwrap());
        drop(again);

        // A reboot: new memory, the durable table. A displaced key keeps
        // its replacement although it arrives first now.
        let fresh = open_table(&memory(16));
        assert_eq!(fresh.attach_collisions(&path).unwrap(), 2);
        let second = Dir::new(&fresh, oid(2), b"src");
        let third = Dir::new(&fresh, oid(3), b"lib");
        let holder = Dir::new(&fresh, oid(1), b"src");
        assert_eq!(fresh.lookup_at(natural, &second.node(), &trees).unwrap(), replaced);
        assert_eq!(fresh.lookup(&holder.node(), &trees).unwrap(), natural);
        assert_eq!(fresh.lookup_at(natural, &third.node(), &trees).unwrap(), also);
        // A new collision takes a serial no record uses.
        let fifth = Dir::new(&fresh, oid(6), b"src");
        let newest = fresh.lookup_at(natural, &fifth.node(), &trees).unwrap();
        assert_eq!(newest, hr_core::replacement_ino(2, natural).unwrap());
        drop(fresh);
        assert_eq!(std::fs::read(&path).unwrap().len(), 32 + 3 * COLLISION_RECORD_LEN);
    }

    #[test]
    fn the_collisions_file_drops_a_torn_tail_and_refuses_damage() {
        let stores = Stores::new("collisions-file");
        let trees = stores.trees.snapshot();
        let path = stores.dir.join("collisions");
        let table = open_table(&memory(16));
        table.attach_collisions(&path).unwrap();
        let holder = Dir::new(&table, oid(1), b"src");
        let natural = holder.key.natural_ino();
        table.lookup(&holder.node(), &trees).unwrap();
        for commit in 2..5 {
            let displaced = Dir::new(&table, oid(commit), b"src");
            table.lookup_at(natural, &displaced.node(), &trees).unwrap();
        }
        drop(table);
        let whole = std::fs::read(&path).unwrap();
        assert_eq!(whole.len(), 32 + 3 * COLLISION_RECORD_LEN);
        let attach = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            let table = open_table(&memory(4));
            let records = table.attach_collisions(&path);
            (records, std::fs::read(&path).unwrap().len())
        };

        // A last append cut at any byte is dropped: its id was not used.
        for cut in [1, 64, 143] {
            let (records, len) = attach(&whole[..whole.len() - cut]);
            assert_eq!((records.unwrap(), len), (2, 32 + 2 * COLLISION_RECORD_LEN), "cut {cut}");
        }
        // A last record that fails its checksum likewise.
        let mut torn = whole.clone();
        torn[whole.len() - 10] ^= 1;
        let (records, len) = attach(&torn);
        assert_eq!((records.unwrap(), len), (2, 32 + 2 * COLLISION_RECORD_LEN));
        // Damage before the end is not a torn append: refused, and the
        // file is left as it is.
        for flip in [32, 32 + 70, 32 + 128, 32 + COLLISION_RECORD_LEN + 5] {
            let mut damaged = whole.clone();
            damaged[flip] ^= 1;
            let (records, len) = attach(&damaged);
            assert!(matches!(records, Err(SnapfsError::Durable(_))), "byte {flip}");
            assert_eq!(len, whole.len());
        }
        // The header's own damage and another file kind.
        let mut damaged = whole.clone();
        damaged[9] ^= 1;
        assert!(matches!(attach(&damaged).0, Err(SnapfsError::Durable(_))));
        assert!(matches!(attach(b"HRROOTS\0").0, Err(SnapfsError::Durable(_))));
        // The whole file, and an absent one.
        assert_eq!(attach(&whole).0.unwrap(), 3);
        std::fs::remove_file(&path).unwrap();
        let table = open_table(&memory(4));
        assert_eq!(table.attach_collisions(&path).unwrap(), 0);
        assert_eq!(std::fs::read(&path).unwrap(), COLLISIONS_FILE.header(32));
        let missing = table.attach_collisions(&stores.dir.join("no/such/dir/collisions"));
        assert!(matches!(missing, Err(SnapfsError::Durable(_))));
    }

    #[test]
    fn an_encoded_key_is_the_documented_bytes() {
        let owner = Owner { uid: 0x0102_0304, gid: 0x0506_0708 };
        let path = PathHash::from_bytes([0xee; 16]);
        let file = InoKey::File {
            owner,
            path,
            content: ContentId::Lfs(Sha256::from_bytes([0xab; 32])),
            file_type: FileType::Executable,
        };
        let mut expected = vec![1, 0, 0, 0, 4, 3, 2, 1, 8, 7, 6, 5];
        expected.extend_from_slice(&[0xee; 16]);
        expected.push(2);
        expected.extend_from_slice(&[0xab; 32]);
        expected.extend_from_slice(&[b'x', 0, 0]);
        assert_eq!(encode_key(&file).as_slice(), expected);
        let blob = InoKey::File {
            owner,
            path,
            content: ContentId::Blob(oid(0xcd)),
            file_type: FileType::Symlink,
        };
        let encoded = encode_key(&blob);
        assert_eq!(
            (encoded[28], &encoded[29..49], &encoded[49..61]),
            (1, &[0xcd; 20][..], &[0; 12][..])
        );
        assert_eq!(encoded[61], b'l');
        let dir = InoKey::Dir { owner, commit: oid(0x11), path };
        let mut expected = vec![2, 0, 0, 0, 4, 3, 2, 1, 8, 7, 6, 5];
        expected.extend_from_slice(&[0x11; 20]);
        expected.extend_from_slice(&[0xee; 16]);
        expected.extend_from_slice(&[0; 16]);
        assert_eq!(encode_key(&dir).as_slice(), expected);
    }

    #[test]
    fn the_index_and_the_free_list_grow_with_the_table() {
        let stores = Stores::new("growth");
        let trees = stores.trees.snapshot();
        let table = open_table(&memory(6000));
        let dirs: Vec<Dir> =
            (0..5000u32).map(|n| Dir::new(&table, oid(1), format!("dir/{n}").as_bytes())).collect();
        let inos: Vec<u64> =
            dirs.iter().map(|dir| table.lookup(&dir.node(), &trees).unwrap()).collect();
        // Past several doublings of the index and of the link segments,
        // every node resolves to its own path.
        assert_eq!(table.len(), 5000);
        for (dir, ino) in dirs.iter().zip(&inos) {
            assert_eq!(table.get(*ino).unwrap().path_hash, dir.path);
        }
        let bytes = table.table_bytes();
        for ino in &inos {
            table.forget(*ino, 1);
        }
        assert_eq!((table.len(), table.dead()), (0, 5000));
        assert!(inos.iter().all(|ino| table.get(*ino).is_none()));
        // 5000 other nodes take the 5000 dead slots, the one that was
        // forgotten last first.
        let others: Vec<Dir> = (0..5000u32)
            .map(|n| Dir::new(&table, oid(1), format!("other/{n}").as_bytes()))
            .collect();
        for (n, dir) in others.iter().enumerate() {
            let ino = table.lookup(&dir.node(), &trees).unwrap();
            let node = table.get(ino).unwrap();
            assert_eq!(node.path_hash, dir.path);
            assert_eq!(node.at.generation, 1);
            if n == 0 {
                assert_eq!(node.at.slot, 4999);
            }
        }
        assert_eq!((table.len(), table.dead(), table.table_bytes()), (5000, 0, bytes));
        assert!(inos.iter().all(|ino| table.get(*ino).is_none()));
        // The reservation is used up: the next node is refused, and the
        // table is as it was.
        let table = open_table(&memory(3));
        for n in 0..3u8 {
            table.lookup(&Dir::new(&table, oid(1), &[b'a' + n]).node(), &trees).unwrap();
        }
        let refused = table.lookup(&Dir::new(&table, oid(1), b"d").node(), &trees);
        assert!(matches!(refused, Err(SnapfsError::NodeTableFull(_))));
        assert_eq!((table.len(), table.dead()), (3, 0));
    }

    #[test]
    fn lookups_forgets_and_reads_race_without_losing_a_count() {
        let stores = Stores::new("race");
        // Fewer slots than keys: slots are reused under the readers.
        let table = Arc::new(open_table(&memory(24)));
        let dirs: Arc<Vec<Dir>> = Arc::new(
            (0..48u32).map(|n| Dir::new(&table, oid(1), format!("d{n}").as_bytes())).collect(),
        );
        let trees = Arc::new(stores.trees.snapshot().into_arc());
        let failed = Arc::new(AtomicBool::new(false));
        let threads: Vec<_> = (0..6u64)
            .map(|thread| {
                let (table, dirs, trees, failed) = (
                    Arc::clone(&table),
                    Arc::clone(&dirs),
                    Arc::clone(&trees),
                    Arc::clone(&failed),
                );
                std::thread::spawn(move || {
                    let mut state = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(thread + 1);
                    let mut refused = 0u64;
                    for _ in 0..40_000 {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        let dir = &dirs[(state % 48) as usize];
                        let Ok(ino) = table.lookup(&dir.node(), &trees) else {
                            // The table is full of nodes other threads hold.
                            refused += 1;
                            continue;
                        };
                        // While this thread holds a lookup, the node
                        // resolves, and to the key it was issued for.
                        let held = table.get(ino);
                        let right = ino == dir.key.natural_ino()
                            && held
                                .is_some_and(|node| node.path_hash == dir.path && node.ino == ino);
                        if !right {
                            failed.store(true, ORDER);
                        }
                        table.forget(ino, 1);
                    }
                    refused
                })
            })
            .collect();
        let refused: u64 = threads.into_iter().map(|thread| thread.join().unwrap()).sum();
        assert!(!failed.load(ORDER));
        // Six threads hold at most six nodes at once: nothing was refused
        // for lack of room, and every count came back to zero.
        assert_eq!(refused, 0);
        assert_eq!(table.len(), 0);
        assert!(table.dead() <= 24);
        assert!(dirs.iter().all(|dir| table.get(dir.key.natural_ino()).is_none()));
        // The table still works: every key can be issued and resolved.
        let trees = stores.trees.snapshot();
        for dir in dirs.iter().take(24) {
            let ino = table.lookup(&dir.node(), &trees).unwrap();
            assert_eq!(table.get(ino).unwrap().path_hash, dir.path);
        }
        assert_eq!((table.len(), table.dead()), (24, 0));
    }
}
