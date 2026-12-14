//! The request core: one request in, one reply out, from hr-store.
//!
//! What each opcode does (architecture, section 5.4):
//!
//! | Opcode | Answer |
//! | --- | --- |
//! | LOOKUP | At the root: a view name whose contract version is `hr_core::STAT_CONTRACT_VERSION`; any other is `ENOENT` with no timeout. In a view: a commit id in lower-case hex, found in the [`SnapshotCatalog`]; an incomplete commit is `ENOENT` with no timeout, so it is asked again. Below a commit: a binary search in the parent's tree record. A hit carries the derived id and full attributes with infinite timeouts; a miss is a negative entry with an infinite timeout. A gitlink is an empty directory. |
//! | GETATTR | The node table, then the tree entry: `hr_core::StatFields`, with the owner of the node's view. A file's entry is checked against its node id before it is used: a slot that names another entry is `EIO`. |
//! | READDIRPLUS, READDIR | `.` and `..`, then a slice of the tree record in git's tree order; every entry of a READDIRPLUS reply but those two counts a lookup. The root and a view directory list nothing: a commit is reached by name. |
//! | READLINK | The blob; an absent one parks like a READ. |
//! | READ | `hr_store::BlobSnapshot::read_range` straight into the reply buffer: the cost follows the range, not the blob. An absent blob parks the request with the [`MissHandler`]. |
//! | OPEN, OPENDIR | `ENOSYS`: the kernel stops sending them. |
//! | IOCTL | `ENOTTY`. |
//! | STATFS | `hr_fuse::abi::statfs_reply`. |
//! | FORGET, BATCH_FORGET | The node table; no reply. |
//! | INTERRUPT | [`MissHandler::cancel`] for the request it names; no reply. |
//! | GETXATTR, LISTXATTR, ACCESS | `ENOSYS`: the kernel stops asking, and its callers see `EOPNOTSUPP` for an attribute [run on Linux 7.0.0-15 by `tests/mount.rs`: two requests for six calls] and success for an access check [src: Linux v6.12 `fs/fuse/dir.c`; the reply of `spikes/lazy-worktree-prototype`]. `ENODATA` would be asked again for every attribute of every file. |
//! | RELEASE, RELEASEDIR, DESTROY | Success, with no payload: there is nothing to release. |
//! | any write-side opcode | `EROFS`. |
//! | anything else (FLUSH, FSYNC, LSEEK, STATX, ...) | `ENOSYS`: the kernel stops sending the ones it can do without (one FLUSH and one STATX per session on Linux 7.0.0-15, `tests/mount.rs`). |
//!
//! Invariants the implementation must keep:
//!
//! - Every stat value comes from `hr_core::StatFields`; nothing here
//!   computes a mode, a time or an inode number (INV-STAT-CONTRACT).
//! - No request allocates, takes a lock that another request holds for
//!   longer than a table probe, or blocks, except a READ of an absent
//!   blob, which parks and frees its thread.
//! - A reply is sent on the transport its request was received from,
//!   also when another thread sends it later (`hr_fuse::transport`).
//! - Corrupt data is `EIO` and is counted; it is never returned
//!   (INV-VERIFIED-CONTENT). `EIO` and `ENOENT` for an incomplete commit
//!   are never cached.
//! - Every request increments exactly one `snapfs.req.*` counter; a
//!   negative LOOKUP also increments `snapfs.req.lookup_negative`.
//!
//! ## A parked READ
//!
//! A READ that finds its blob absent builds a [`Miss`] and a
//! [`ParkedRead`], hands both to the [`MissHandler`] and returns
//! [`Handled::Parked`]; its thread serves the next request. It ends in
//! exactly one of four ways:
//!
//! | End | Who | The reader sees |
//! | --- | --- | --- |
//! | [`ParkedRead::complete`] with content | the fetch finished | the bytes |
//! | `complete` with [`MissOutcome::Failed`] | the fetch failed, or the deadline passed | `EIO`, uncached |
//! | `complete` with [`MissOutcome::Interrupted`] | the reader was killed (INTERRUPT) | `EINTR` |
//! | [`ParkedRead::abandon`] | snapfs is draining | nothing yet: the kernel sends the READ again to the next snapfs |
//!
//! Dropping a `ParkedRead` that was neither completed nor abandoned is a
//! defect of the handler and answers `EIO`: no request is left
//! unanswered by accident.
//!
//! The deadline of a miss is one park timeout after the READ was first
//! read by any process, not after this process read it: the ages the
//! holder hands over ([`Snapfs::seed_ages`]) carry the time a resent
//! READ has already waited.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hr_api::config::SnapfsConfig;
use hr_api::event::EventSink;
use hr_common::{Counter, Counters, View};
use hr_core::stat::{CLEAN_NSEC, DIR_NLINK, FILE_NLINK};
use hr_core::{ContentId, InoKey, Mode, Oid, Owner, PathHash, StatFields, TreeEntryRef};
use hr_fuse::FuseError;
use hr_fuse::abi::{self, Errno, InHeader, Opcode, OutHeader};
use hr_fuse::holder::RequestAge;
use hr_fuse::session::Negotiated;
use hr_fuse::transport::{ThreadBuffers, Transport, TransportError};
use hr_store::{BlobStore, Frame, TreeSnapshot, TreeStore};

use crate::SnapfsError;
use crate::node::{self, NewNode, Node, NodeKind, NodeTable};

/// `st_blksize` of every node, and the unit `st_blocks` is not counted
/// in (that one is 512 bytes, as `stat(2)` defines it).
const BLOCK_SIZE: u32 = 4096;

/// The unit of `st_blocks`.
const STAT_BLOCK: u64 = 512;

/// `ENAMETOOLONG`: a name or a link target no Linux file system holds.
const ENAMETOOLONG: Errno = Errno(36);

/// Longest name of a directory entry (`NAME_MAX`). A tree can hold a
/// longer one; a plain checkout cannot, and neither does the mount.
const NAME_MAX: usize = 255;

/// Longest symlink target (`PATH_MAX` less the terminator): what the
/// kernel accepts in a READLINK reply.
const SYMLINK_MAX: u64 = 4095;

/// `DT_DIR`, the directory type of a `fuse_dirent`.
const DT_DIR: u32 = 4;

/// Size of the fixed part of `fuse_dirent`, before the name.
const DIRENT_LEN: usize = 24;

/// Size of `fuse_notify_inval_entry_out`.
const INVAL_ENTRY_LEN: usize = 16;

/// Which commits can be shown. The daemon implements it over
/// `hr_fetch::Roots`.
pub trait SnapshotCatalog: Send + Sync {
    /// The root tree of a commit whose tree closure is complete in the
    /// store, `None` otherwise. Called on the LOOKUP of a commit
    /// directory; must not block.
    fn root_tree(&self, commit: &Oid) -> Option<Oid>;
}

/// A READ that found its blob absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Miss {
    /// The content to fetch.
    pub id: ContentId,
    /// The commit the file's node was first issued under
    /// (`node::Node::commit`): always known. The unit of the fetcher's
    /// bulk switch.
    pub commit: Oid,
    /// The tree that lists the file.
    pub dir_tree: Oid,
    /// The tree that lists that directory, when the node's parent hint
    /// still holds (`node::NodeTable::parent_of`, twice).
    pub parent_tree: Option<Oid>,
    /// When the READ fails with `EIO`: one park timeout after it was
    /// first read by any process.
    pub deadline: Instant,
    /// `hr_fuse::abi::request_key` of the READ: what
    /// [`MissHandler::cancel`] names.
    pub key: u64,
}

/// How a parked READ ends with a reply.
#[derive(Debug, Clone)]
pub enum MissOutcome {
    /// The blob is in the store now.
    Stored,
    /// The verified hr-store frame of the blob, shared by every waiter:
    /// its batch has not committed yet, or the store is full (section
    /// 8.4). The reply is cut from it with `hr_store::Frame::read_range`;
    /// nobody copies the blob.
    Frame(Arc<[u8]>),
    /// The fetch failed or the bound passed: `EIO`, uncached.
    Failed,
    /// The reader was interrupted: `EINTR`.
    Interrupted,
}

/// A parked READ (or READLINK: its reply has the same shape). See the
/// module documentation for how it ends.
pub struct ParkedRead {
    fs: Arc<Snapfs>,
    transport: Arc<dyn Transport>,
    unique: u64,
    /// The content the request is answered from. Kept here, not looked
    /// up again by node id: the answer does not depend on what the node
    /// table holds when the fetch ends.
    id: ContentId,
    offset: u64,
    /// Bytes the reply must hold: the request's size, cut at the end of
    /// the content as the tree record states it.
    size: u32,
    deadline: Instant,
    done: bool,
}

impl std::fmt::Debug for ParkedRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParkedRead")
            .field("unique", &self.unique)
            .field("id", &self.id)
            .field("offset", &self.offset)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl ParkedRead {
    /// The request's id, as it was read (with the resend bit, if set).
    #[must_use]
    pub fn unique(&self) -> u64 {
        self.unique
    }

    /// The request's identity across resends.
    #[must_use]
    pub fn key(&self) -> u64 {
        abi::request_key(self.unique)
    }

    /// Answer the READ, on the transport it was read from. May be called
    /// from any thread.
    pub fn complete(mut self, outcome: MissOutcome) {
        self.done = true;
        self.fs.finish_read(&self, outcome);
    }

    /// Leave the READ unanswered, for a drain: the holder's resend
    /// notification makes the kernel send it again to the next snapfs.
    /// Nothing is written.
    pub fn abandon(mut self) {
        self.done = true;
        self.fs.forget_parked(self.key());
        self.fs.deps.counters.inc(Counter::SnapfsMissAbandoned);
    }
}

impl Drop for ParkedRead {
    fn drop(&mut self) {
        if !self.done {
            self.fs.finish_read(self, MissOutcome::Failed);
        }
    }
}

/// Who fetches missing blobs. The daemon implements it over
/// `hr_fetch::Fetcher`.
pub trait MissHandler: Send + Sync {
    /// A READ parked on `miss`. Must not block: it queues the fetch and
    /// returns. The handler ends `read` when the blob is readable, when
    /// the fetch failed, at `miss.deadline`, or when it is shut down for
    /// a drain, whichever is first.
    fn blob_missing(&self, miss: Miss, read: ParkedRead);

    /// The reader of the READ with this key was interrupted: end it with
    /// [`MissOutcome::Interrupted`] now. Unknown keys are ignored. Must
    /// not block.
    fn cancel(&self, key: u64);
}

/// What the core is built from.
pub struct SnapfsDeps {
    /// Tree records, read-only use.
    pub trees: Arc<TreeStore>,
    /// Blob frames, read-only use.
    pub blobs: Arc<BlobStore>,
    /// The node table, in memory the holder owns.
    pub nodes: NodeTable,
    /// Which commits can be shown.
    pub catalog: Arc<dyn SnapshotCatalog>,
    /// Who fetches missing blobs.
    pub misses: Arc<dyn MissHandler>,
    /// The process's counters (`snapfs.*`).
    pub counters: Arc<Counters>,
    /// The process's event sink. The core emits nothing on it: a request
    /// is not an operation with an event of its own, only counters.
    pub events: Arc<dyn EventSink>,
}

impl std::fmt::Debug for SnapfsDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapfsDeps").field("nodes", &self.nodes).finish_non_exhaustive()
    }
}

/// What [`Snapfs::handle`] did with a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handled {
    /// The reply is in the thread's reply buffer: send it.
    Reply,
    /// The opcode has no reply.
    NoReply,
    /// The request was parked with the [`MissHandler`], which answers it.
    Parked,
}

/// The file system. One per process, shared by every request thread.
pub struct Snapfs {
    deps: SnapfsDeps,
    negotiated: Negotiated,
    config: SnapfsConfig,
    /// When each unanswered READ was first read, by request key: seeded
    /// from the holder's ages, added to when a READ parks, removed when
    /// it ends. Touched only on the miss path.
    first_seen: Mutex<BTreeMap<u64, Instant>>,
    /// The owners whose views are served, when the daemon said so
    /// ([`Snapfs::serve_owners`]).
    owners: std::sync::OnceLock<hr_common::IdMap>,
}

impl std::fmt::Debug for Snapfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapfs").field("negotiated", &self.negotiated).finish_non_exhaustive()
    }
}

/// A node as LOOKUP and READDIRPLUS report it.
struct Issued {
    ino: u64,
    fields: StatFields,
    directory: bool,
}

/// The name in the body of a LOOKUP: the bytes before the terminator.
fn name_of(body: &[u8]) -> Option<&[u8]> {
    body.split(|byte| *byte == 0).next().filter(|name| !name.is_empty())
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    bytes.get(at..at + 4)?.first_chunk().map(|chunk| u32::from_le_bytes(*chunk))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    bytes.get(at..at + 8)?.first_chunk().map(|chunk| u64::from_le_bytes(*chunk))
}

/// A canonical decimal number: no sign, no leading zero, within `u32`.
fn decimal(text: &[u8]) -> Option<u32> {
    if text.is_empty() || text.len() > 10 || (text[0] == b'0' && text.len() > 1) {
        return None;
    }
    let mut value = 0u64;
    for byte in text {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u64::from(byte - b'0');
    }
    u32::try_from(value).ok()
}

/// A view from its directory name, `v<contract>-<uid>-<gid>`: what
/// `View::from_str` accepts, without its allocations.
fn parse_view(name: &[u8]) -> Option<View> {
    let mut parts = name.strip_prefix(b"v")?.split(|byte| *byte == b'-');
    let contract = decimal(parts.next()?)?;
    let uid = decimal(parts.next()?)?;
    let gid = decimal(parts.next()?)?;
    parts.next().is_none().then_some(View { contract, uid, gid })
}

/// A commit from its directory name: forty lower-case hex digits. One
/// commit has one name.
fn parse_commit(name: &[u8]) -> Option<Oid> {
    Oid::from_hex(name).ok().filter(|commit| commit.to_hex().as_slice() == name)
}

/// The attributes of the mount root, which has no tree: a directory of
/// root's with the first clean time.
fn root_fields() -> Option<StatFields> {
    let owner = Owner { uid: 0, gid: 0 };
    let fields = StatFields::for_root_tree(&Oid::ZERO, hr_core::ino::DIR_INO_FIRST, owner).ok()?;
    Some(StatFields { ino: abi::ROOT_ID, ..fields })
}

/// Start a reply: room for the header, which [`end_reply`] fills in.
fn begin_reply(reply: &mut Vec<u8>) {
    reply.clear();
    reply.extend_from_slice(&[0; abi::OUT_HEADER_LEN]);
}

/// Write the header of a reply whose payload follows it in `reply`.
fn end_reply(reply: &mut [u8], unique: u64) {
    let header = OutHeader::ok(unique, reply.len().saturating_sub(abi::OUT_HEADER_LEN)).encode();
    if let Some(start) = reply.get_mut(..abi::OUT_HEADER_LEN) {
        start.copy_from_slice(&header);
    }
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// `fuse_attr`. Every value the stat contract fixes comes from `fields`;
/// the rest are the constants the contract leaves free: the link count
/// of hr-core, blocks from the size, the clean time as access time.
fn put_attr(out: &mut Vec<u8>, fields: &StatFields, directory: bool) {
    let time = u64::try_from(fields.mtime_sec).unwrap_or(0);
    let change = u64::try_from(fields.ctime_sec).unwrap_or(0);
    put_u64(out, fields.ino);
    put_u64(out, fields.size);
    put_u64(out, fields.size.div_ceil(STAT_BLOCK));
    put_u64(out, time);
    put_u64(out, time);
    put_u64(out, change);
    put_u32(out, CLEAN_NSEC);
    put_u32(out, CLEAN_NSEC);
    put_u32(out, CLEAN_NSEC);
    put_u32(out, fields.mode);
    put_u32(out, if directory { DIR_NLINK } else { FILE_NLINK });
    put_u32(out, fields.uid);
    put_u32(out, fields.gid);
    put_u32(out, 0);
    put_u32(out, BLOCK_SIZE);
    put_u32(out, 0);
}

/// `fuse_entry_out` for a node: its id and attributes, valid for ever.
fn put_entry(out: &mut Vec<u8>, issued: &Issued) {
    put_u64(out, issued.ino);
    put_u64(out, 0);
    put_u64(out, abi::TIMEOUT_FOREVER_SECS);
    put_u64(out, abi::TIMEOUT_FOREVER_SECS);
    put_u32(out, 0);
    put_u32(out, 0);
    put_attr(out, &issued.fields, issued.directory);
}

/// `fuse_entry_out` with no node: in a LOOKUP reply a negative entry that
/// never expires; in a READDIRPLUS reply an entry the kernel takes no
/// reference for.
fn put_no_entry(out: &mut Vec<u8>, entry_valid: u64) {
    put_u64(out, 0);
    put_u64(out, 0);
    put_u64(out, entry_valid);
    out.extend_from_slice(&[0; abi::ENTRY_OUT_LEN - 24]);
}

/// `fuse_dirent`, padded to eight bytes. `next` is the offset a later
/// READDIR continues from.
fn put_dirent(out: &mut Vec<u8>, ino: u64, next: u64, kind: u32, name: &[u8]) {
    put_u64(out, ino);
    put_u64(out, next);
    put_u32(out, u32::try_from(name.len()).unwrap_or(0));
    put_u32(out, kind);
    out.extend_from_slice(name);
    let padding = name.len().next_multiple_of(8) - name.len();
    out.extend_from_slice(&[0; 8][..padding]);
}

/// The `d_type` of a mode: its file type bits.
const fn dirent_type(mode: u32) -> u32 {
    (mode >> 12) & 0xf
}

impl Snapfs {
    /// A file system over its dependencies, for a session whose INIT is
    /// complete.
    pub fn new(
        deps: SnapfsDeps,
        negotiated: Negotiated,
        config: SnapfsConfig,
    ) -> Result<Arc<Snapfs>, SnapfsError> {
        if root_fields().is_none() {
            return Err(SnapfsError::NodeTable("the stat contract refuses the mount root".into()));
        }
        deps.nodes.count_into(Arc::clone(&deps.counters));
        Ok(Arc::new(Snapfs {
            deps,
            negotiated,
            config,
            first_seen: Mutex::new(BTreeMap::new()),
            owners: std::sync::OnceLock::new(),
        }))
    }

    /// What was negotiated in INIT.
    #[must_use]
    pub fn negotiated(&self) -> &Negotiated {
        &self.negotiated
    }

    /// The settings.
    #[must_use]
    pub fn config(&self) -> &SnapfsConfig {
        &self.config
    }

    /// The dependencies, for the daemon's control socket (statistics,
    /// collection).
    #[must_use]
    pub fn deps(&self) -> &SnapfsDeps {
        &self.deps
    }

    /// Whether a view may be served: its contract version is the one this
    /// build computes. A contract change is a new view (architecture,
    /// section 5.1); serving an older contract beside the current one is
    /// the contract upgrade drill of milestone M4.
    #[must_use]
    pub fn view_served(view: View) -> bool {
        view.contract == hr_core::STAT_CONTRACT_VERSION
    }

    /// Serve only the views whose owner is one of `ids`: the uids and
    /// gids the user namespace of the daemon maps. Set once, by the
    /// daemon, before the first request; a file system that was never
    /// told (the core over a fake kernel, which has no namespace)
    /// serves every owner.
    ///
    /// In the one-identity namespace of the rootless tier the kernel
    /// shows the files of any other owner as the overflow id (65534):
    /// git would compare that with the owner in an index, and an overlay
    /// could not copy such a file up as its owner. A view like that is
    /// not served at all (`hr_common::identity`).
    pub fn serve_owners(&self, ids: hr_common::IdMap) {
        // A second call keeps the first map: the namespace of a process
        // does not change under it.
        let _ = self.owners.set(ids);
    }

    /// Whether this file system serves a view: [`Snapfs::view_served`],
    /// and its owner exists where the daemon runs.
    #[must_use]
    pub fn serves(&self, view: View) -> bool {
        Snapfs::view_served(view)
            && self.owners.get().is_none_or(|ids| ids.maps(view.uid, view.gid))
    }

    /// Take over the ages of the requests the holder had parked, read at
    /// `now`: a READ that comes back after the resend notification keeps
    /// the time it has already waited. Called once, before the request
    /// threads start.
    ///
    /// An age is dropped when its request is answered: by
    /// [`Snapfs::handle`] for a resent request that needs no fetch, or
    /// when its parked READ ends. Ages whose request never came back (the
    /// reader was killed before the resend) are dropped here, at the next
    /// handover, once they are two park timeouts old.
    pub fn seed_ages(&self, ages: &[RequestAge], now: Instant) {
        let horizon = Duration::from_millis(self.config.park_timeout_ms) * 2;
        if let Ok(mut first_seen) = self.first_seen.lock() {
            first_seen.retain(|_, first| now.saturating_duration_since(*first) < horizon);
            for age in ages {
                let waited = Duration::from_millis(u64::from(age.age_ms));
                first_seen.insert(age.key, now.checked_sub(waited).unwrap_or(now));
            }
        }
    }

    /// The age of every READ parked now, read at `now`: what the daemon
    /// sends the holder before `Release`, so that the next snapfs bounds
    /// them from their first read.
    #[must_use]
    pub fn parked_ages(&self, now: Instant) -> Vec<RequestAge> {
        let Ok(first_seen) = self.first_seen.lock() else { return Vec::new() };
        first_seen
            .iter()
            .map(|(key, first)| RequestAge {
                key: *key,
                age_ms: u32::try_from(now.saturating_duration_since(*first).as_millis())
                    .unwrap_or(u32::MAX),
            })
            .collect()
    }

    /// Park a READ that was read from `transport` at `now`: record its
    /// first-seen time, unless the holder's ages already hold one, and
    /// return its deadline and the handle that ends it. `read` is the
    /// request's `unique`, the content it reads, the offset and the
    /// number of bytes its reply must hold.
    pub(crate) fn park(
        self: &Arc<Self>,
        transport: &Arc<dyn Transport>,
        read: (u64, ContentId, u64, u32),
        now: Instant,
    ) -> (Instant, ParkedRead) {
        let (unique, id, offset, size) = read;
        let park = Duration::from_millis(self.config.park_timeout_ms);
        let deadline = match self.first_seen.lock() {
            Ok(mut first_seen) => *first_seen.entry(abi::request_key(unique)).or_insert(now) + park,
            Err(_) => now + park,
        };
        self.deps.counters.inc(Counter::SnapfsMissParked);
        let parked = ParkedRead {
            fs: Arc::clone(self),
            transport: Arc::clone(transport),
            unique,
            id,
            offset,
            size,
            deadline,
            done: false,
        };
        (deadline, parked)
    }

    fn forget_parked(&self, key: u64) {
        if let Ok(mut first_seen) = self.first_seen.lock() {
            first_seen.remove(&key);
        }
    }

    /// Handle one request. `request` is the whole message as read from
    /// `transport`. On [`Handled::Reply`] the complete reply, header
    /// included, is in `buffers.reply`, to be sent on `transport`. A
    /// parked READ keeps `transport` and is answered on it later.
    pub fn handle(
        self: &Arc<Self>,
        request: &[u8],
        buffers: &mut ThreadBuffers,
        transport: &Arc<dyn Transport>,
    ) -> Handled {
        let reply = &mut buffers.reply;
        reply.clear();
        let Some(header) = InHeader::parse(request) else { return Handled::NoReply };
        let body = request.get(abi::IN_HEADER_LEN..header.len as usize).unwrap_or_default();
        let counters = &self.deps.counters;
        let outcome = match header.opcode {
            Opcode::Lookup => {
                counters.inc(Counter::SnapfsLookup);
                self.lookup(&header, body, reply).map(|()| Handled::Reply)
            }
            Opcode::Getattr => {
                counters.inc(Counter::SnapfsGetattr);
                self.getattr(&header, reply).map(|()| Handled::Reply)
            }
            Opcode::Readdirplus => {
                counters.inc(Counter::SnapfsReaddirplus);
                self.readdir(&header, body, reply, true).map(|()| Handled::Reply)
            }
            Opcode::Readdir => {
                counters.inc(Counter::SnapfsReaddir);
                self.readdir(&header, body, reply, false).map(|()| Handled::Reply)
            }
            Opcode::Read => {
                counters.inc(Counter::SnapfsRead);
                self.read(&header, body, reply, transport)
            }
            Opcode::Readlink => {
                counters.inc(Counter::SnapfsReadlink);
                self.readlink(&header, reply, transport)
            }
            Opcode::Statfs => {
                counters.inc(Counter::SnapfsStatfs);
                reply.extend_from_slice(&abi::statfs_reply(header.unique));
                Ok(Handled::Reply)
            }
            Opcode::Open => {
                counters.inc(Counter::SnapfsOpen);
                Err(Errno::ENOSYS)
            }
            Opcode::Opendir => {
                counters.inc(Counter::SnapfsOpendir);
                Err(Errno::ENOSYS)
            }
            Opcode::Release | Opcode::Releasedir => {
                counters.inc(Counter::SnapfsRelease);
                reply.extend_from_slice(&OutHeader::ok(header.unique, 0).encode());
                Ok(Handled::Reply)
            }
            Opcode::Ioctl => {
                counters.inc(Counter::SnapfsIoctl);
                Err(Errno::ENOTTY)
            }
            Opcode::Getxattr | Opcode::Listxattr => {
                counters.inc(Counter::SnapfsXattr);
                Err(Errno::ENOSYS)
            }
            Opcode::Access => {
                counters.inc(Counter::SnapfsAccess);
                Err(Errno::ENOSYS)
            }
            Opcode::Forget => {
                counters.inc(Counter::SnapfsForget);
                if let Some(lookups) = u64_at(body, 0) {
                    self.deps.nodes.forget(header.nodeid, lookups);
                }
                Ok(Handled::NoReply)
            }
            Opcode::BatchForget => {
                counters.inc(Counter::SnapfsForget);
                let count = u32_at(body, 0).unwrap_or(0) as usize;
                let (entries, _) = body.get(8..).unwrap_or_default().as_chunks::<16>();
                for one in entries.iter().take(count) {
                    if let (Some(ino), Some(lookups)) = (u64_at(one, 0), u64_at(one, 8)) {
                        self.deps.nodes.forget(ino, lookups);
                    }
                }
                Ok(Handled::NoReply)
            }
            Opcode::Interrupt => {
                counters.inc(Counter::SnapfsInterrupt);
                if let Some(target) = abi::interrupt_target(request) {
                    self.deps.misses.cancel(abi::request_key(target));
                }
                Ok(Handled::NoReply)
            }
            Opcode::Destroy => {
                counters.inc(Counter::SnapfsOther);
                reply.extend_from_slice(&OutHeader::ok(header.unique, 0).encode());
                Ok(Handled::Reply)
            }
            Opcode::Init => {
                // The holder completed INIT; a second one is not a
                // request this session can have.
                counters.inc(Counter::SnapfsOther);
                Err(Errno::EIO)
            }
            Opcode::Other(raw) => {
                counters.inc(Counter::SnapfsOther);
                Err(if writes(raw) { Errno::EROFS } else { Errno::ENOSYS })
            }
        };
        let handled = match outcome {
            Ok(handled) => handled,
            Err(errno) => {
                self.error_reply(reply, header.unique, errno);
                Handled::Reply
            }
        };
        // A request the kernel sent again may have an age from the
        // holder; answered here, it needs it no more. Only resent
        // requests touch the map.
        if handled != Handled::Parked && header.unique & abi::UNIQUE_RESEND != 0 {
            self.forget_parked(abi::request_key(header.unique));
        }
        handled
    }

    /// Replace whatever `reply` holds by an error reply, and count it if
    /// it is `EIO`.
    fn error_reply(&self, reply: &mut Vec<u8>, unique: u64, errno: Errno) {
        if errno == Errno::EIO {
            self.deps.counters.inc(Counter::SnapfsEio);
        }
        reply.clear();
        reply.extend_from_slice(&OutHeader::error(unique, errno).encode());
    }

    fn lookup(&self, header: &InHeader, body: &[u8], reply: &mut Vec<u8>) -> Result<(), Errno> {
        let name = name_of(body).ok_or(Errno::EINVAL)?;
        let trees = self.deps.trees.snapshot();
        let issued = if header.nodeid == abi::ROOT_ID {
            Some(self.lookup_view(name, &trees)?)
        } else {
            let parent = self.deps.nodes.get(header.nodeid).ok_or(Errno::ESTALE)?;
            match parent.kind {
                NodeKind::ViewDir => Some(self.lookup_commit(&parent, name, &trees)?),
                NodeKind::CommitRoot | NodeKind::Directory => {
                    if name.len() > NAME_MAX {
                        return Err(ENAMETOOLONG);
                    }
                    match trees.lookup_position(&parent.tree, name) {
                        Ok(Some((position, entry))) => {
                            Some(self.issue(&trees, &parent, position, &entry)?)
                        }
                        Ok(None) => None,
                        // A tree is never missing below a visible commit:
                        // absent or damaged, it is the same failure.
                        Err(_) => return Err(Errno::EIO),
                    }
                }
                NodeKind::Gitlink => None,
                NodeKind::Regular | NodeKind::Executable | NodeKind::Symlink => {
                    return Err(Errno::ENOTDIR);
                }
            }
        };
        begin_reply(reply);
        match issued {
            Some(issued) => put_entry(reply, &issued),
            None => {
                self.deps.counters.inc(Counter::SnapfsLookupNegative);
                put_no_entry(reply, abi::TIMEOUT_FOREVER_SECS);
            }
        }
        end_reply(reply, header.unique);
        Ok(())
    }

    /// LOOKUP at the mount root: a view directory.
    fn lookup_view(&self, name: &[u8], trees: &TreeSnapshot) -> Result<Issued, Errno> {
        let view = parse_view(name).filter(|view| self.serves(*view)).ok_or(Errno::ENOENT)?;
        let key = node::view_dir_key(view);
        let new = NewNode {
            key: &key,
            kind: NodeKind::ViewDir,
            lfs: false,
            view,
            snapshot: node::NO_INDEX,
            tree: Oid::ZERO,
            entry_index: 0,
            path_hash: PathHash::ROOT,
            parent: None,
        };
        let ino = self.deps.nodes.lookup(&new, trees).map_err(|_| Errno::EIO)?;
        let fields =
            StatFields::for_root_tree(&Oid::ZERO, ino, view.owner()).map_err(|_| Errno::EIO)?;
        Ok(Issued { ino, fields, directory: true })
    }

    /// LOOKUP in a view directory: the root of a commit whose trees are
    /// complete.
    fn lookup_commit(
        &self,
        parent: &Node,
        name: &[u8],
        trees: &TreeSnapshot,
    ) -> Result<Issued, Errno> {
        let commit = parse_commit(name).ok_or(Errno::ENOENT)?;
        let root_tree = self.deps.catalog.root_tree(&commit).ok_or(Errno::ENOENT)?;
        let nodes = &self.deps.nodes;
        let snapshot = nodes.snapshot(parent.view, &commit, &root_tree).map_err(|_| Errno::EIO)?;
        let owner = parent.view.owner();
        let key = InoKey::Dir { owner, commit, path: PathHash::ROOT };
        let new = NewNode {
            key: &key,
            kind: NodeKind::CommitRoot,
            lfs: false,
            view: parent.view,
            snapshot,
            tree: root_tree,
            entry_index: 0,
            path_hash: PathHash::ROOT,
            parent: Some(parent.at),
        };
        let ino = nodes.lookup(&new, trees).map_err(|_| Errno::EIO)?;
        let fields = StatFields::for_root_tree(&root_tree, ino, owner).map_err(|_| Errno::EIO)?;
        Ok(Issued { ino, fields, directory: true })
    }

    /// Issue the node of a tree entry found in `parent`, and count one
    /// kernel lookup for it.
    fn issue(
        &self,
        trees: &TreeSnapshot,
        parent: &Node,
        position: usize,
        entry: &TreeEntryRef<'_>,
    ) -> Result<Issued, Errno> {
        let owner = parent.view.owner();
        let key = entry.ino_key(owner, &parent.commit, &parent.path_hash);
        let (kind, path_hash) = match &key {
            InoKey::File { file_type, path, .. } => (NodeKind::of_file(*file_type), *path),
            InoKey::Dir { path, .. } if entry.mode() == Mode::Gitlink => (NodeKind::Gitlink, *path),
            InoKey::Dir { path, .. } => (NodeKind::Directory, *path),
        };
        let new = NewNode {
            key: &key,
            kind,
            lfs: entry.lfs().is_some(),
            view: parent.view,
            snapshot: parent.snapshot,
            // A file is found through the tree that lists it; a directory
            // and a gitlink are their own object.
            tree: if kind.has_content() { parent.tree } else { *entry.oid() },
            entry_index: u32::try_from(position).map_err(|_| Errno::EIO)?,
            path_hash,
            parent: Some(parent.at),
        };
        let ino = self.deps.nodes.lookup(&new, trees).map_err(|_| Errno::EIO)?;
        let fields = StatFields::for_entry(entry, ino, owner).map_err(|_| Errno::EIO)?;
        Ok(Issued { ino, fields, directory: !kind.has_content() })
    }

    /// The tree entry of a file node and the content it names, checked
    /// against the node id: a slot that was damaged, or that names an
    /// entry of another file, is refused.
    fn file_entry<'s>(
        &self,
        trees: &'s TreeSnapshot,
        node: &Node,
    ) -> Result<(TreeEntryRef<'s>, ContentId), Errno> {
        let entry = trees
            .get(&node.tree)
            .ok()
            .and_then(|tree| tree.entry(node.entry_index as usize).ok())
            .ok_or(Errno::EIO)?;
        let content = entry.content_id().ok_or(Errno::EIO)?;
        let file_type = node.kind.file_type().ok_or(Errno::EIO)?;
        if hr_core::FileType::of_mode(entry.mode()) != Some(file_type) {
            return Err(Errno::EIO);
        }
        let natural = hr_core::file_ino(node.view.owner(), &node.path_hash, &content, file_type);
        Snapfs::check_ino(node, natural)?;
        Ok((entry, content))
    }

    /// A node's id must be the number its key hashes to, or a replacement
    /// for it, which keeps the low 32 bits.
    fn check_ino(node: &Node, natural: u64) -> Result<(), Errno> {
        let matches = if node.replaced {
            node.ino & 0xffff_ffff == natural & 0xffff_ffff
        } else {
            node.ino == natural
        };
        if matches { Ok(()) } else { Err(Errno::EIO) }
    }

    /// The attributes of a node.
    fn fields_of(&self, trees: &TreeSnapshot, node: &Node) -> Result<StatFields, Errno> {
        let owner = node.view.owner();
        let fields = match node.kind {
            NodeKind::Regular | NodeKind::Executable | NodeKind::Symlink => {
                let (entry, _) = self.file_entry(trees, node)?;
                StatFields::for_entry(&entry, node.ino, owner)
            }
            // A directory's entry in its parent states nothing its own
            // object id does not: mode, no size, the time of the id.
            NodeKind::Directory | NodeKind::Gitlink | NodeKind::CommitRoot | NodeKind::ViewDir => {
                Snapfs::check_ino(node, hr_core::dir_ino(owner, &node.commit, &node.path_hash))?;
                StatFields::for_root_tree(&node.tree, node.ino, owner)
            }
        };
        fields.map_err(|_| Errno::EIO)
    }

    fn getattr(&self, header: &InHeader, reply: &mut Vec<u8>) -> Result<(), Errno> {
        let (fields, directory) = if header.nodeid == abi::ROOT_ID {
            (root_fields().ok_or(Errno::EIO)?, true)
        } else {
            let node = self.deps.nodes.get(header.nodeid).ok_or(Errno::ESTALE)?;
            let trees = self.deps.trees.snapshot();
            (self.fields_of(&trees, &node)?, !node.kind.has_content())
        };
        begin_reply(reply);
        put_u64(reply, abi::TIMEOUT_FOREVER_SECS);
        put_u64(reply, 0);
        put_attr(reply, &fields, directory);
        end_reply(reply, header.unique);
        Ok(())
    }

    /// READDIRPLUS and READDIR. Offset `n` continues after the `n`th
    /// entry of the listing: `.`, `..`, then the tree's entries in order.
    fn readdir(
        &self,
        header: &InHeader,
        body: &[u8],
        reply: &mut Vec<u8>,
        plus: bool,
    ) -> Result<(), Errno> {
        let offset = u64_at(body, 8).ok_or(Errno::EINVAL)?;
        let size = u32_at(body, 16).ok_or(Errno::EINVAL)? as usize;
        let limit = abi::OUT_HEADER_LEN + size.min(abi::MAX_REPLY_PAYLOAD);
        let fixed = if plus { abi::DIRENTPLUS_LEN } else { DIRENT_LEN };
        let nodes = &self.deps.nodes;
        let trees = self.deps.trees.snapshot();

        let dir = if header.nodeid == abi::ROOT_ID {
            None
        } else {
            let node = nodes.get(header.nodeid).ok_or(Errno::ESTALE)?;
            if node.kind.has_content() {
                return Err(Errno::ENOTDIR);
            }
            Some(node)
        };
        let listing = match &dir {
            Some(node) if matches!(node.kind, NodeKind::CommitRoot | NodeKind::Directory) => {
                Some(trees.get(&node.tree).map_err(|_| Errno::EIO)?)
            }
            _ => None,
        };
        let own = dir.as_ref().map_or(abi::ROOT_ID, |node| node.ino);
        let total = 2 + listing.as_ref().map_or(0, |tree| tree.len() as u64);

        begin_reply(reply);
        let mut index = offset;
        let mut listed = 0u64;
        while index < total {
            if index < 2 {
                let name: &[u8] = if index == 0 { b"." } else { b".." };
                if reply.len() + fixed + 8 > limit {
                    break;
                }
                let ino = match (&dir, index) {
                    (Some(_), 0) => own,
                    (Some(node), _) if node.kind == NodeKind::ViewDir => abi::ROOT_ID,
                    // The hint to the parent is all a node knows of it;
                    // one that no longer holds leaves the node's own id.
                    (Some(node), _) => nodes.parent_of(node).map_or(own, |parent| parent.ino),
                    (None, _) => abi::ROOT_ID,
                };
                if plus {
                    put_no_entry(reply, 0);
                }
                put_dirent(reply, ino, index + 1, DT_DIR, name);
                index += 1;
                continue;
            }
            let (Some(node), Some(tree)) = (&dir, &listing) else { break };
            let position = usize::try_from(index - 2).map_err(|_| Errno::EIO)?;
            let entry = match tree.entry(position) {
                Ok(entry) => entry,
                Err(_) if reply.len() > abi::OUT_HEADER_LEN => break,
                Err(_) => return Err(Errno::EIO),
            };
            let name = entry.name();
            if name.len() > NAME_MAX {
                index += 1;
                continue;
            }
            if reply.len() + fixed + name.len().next_multiple_of(8) > limit {
                break;
            }
            let kind = dirent_type(entry.mode().lstat_mode());
            if plus {
                // Every entry of the reply is a lookup the kernel holds:
                // counted only once it is certain to be in the reply.
                let issued = match self.issue(&trees, node, position, &entry) {
                    Ok(issued) => issued,
                    Err(_) if reply.len() > abi::OUT_HEADER_LEN => break,
                    Err(errno) => return Err(errno),
                };
                put_entry(reply, &issued);
                put_dirent(reply, issued.ino, index + 1, kind, name);
            } else {
                // No node is issued, so a key that lost its number to a
                // collision is listed under its natural one: the low 32
                // bits, all that a reader of `d_ino` can rely on, agree.
                let key = entry.ino_key(node.view.owner(), &node.commit, &node.path_hash);
                put_dirent(reply, key.natural_ino(), index + 1, kind, name);
            }
            listed += 1;
            index += 1;
        }
        if reply.len() == abi::OUT_HEADER_LEN && index < total {
            // Not one entry fits the caller's buffer.
            return Err(Errno::EINVAL);
        }
        self.deps.counters.add(Counter::SnapfsDirEntries, listed);
        end_reply(reply, header.unique);
        Ok(())
    }

    /// How many bytes of `size` at `offset` a file of `len` bytes has,
    /// within what one reply may carry: the reply buffer, and the largest
    /// READ the session negotiated when it negotiated one.
    fn reply_len(&self, len: u64, offset: u64, size: u32) -> usize {
        let most = match u64::from(self.negotiated.max_read) {
            0 => abi::MAX_REPLY_PAYLOAD as u64,
            max_read => max_read.min(abi::MAX_REPLY_PAYLOAD as u64),
        };
        let wanted = u64::from(size).min(len.saturating_sub(offset)).min(most);
        usize::try_from(wanted).unwrap_or(0)
    }

    fn read(
        self: &Arc<Self>,
        header: &InHeader,
        body: &[u8],
        reply: &mut Vec<u8>,
        transport: &Arc<dyn Transport>,
    ) -> Result<Handled, Errno> {
        let offset = u64_at(body, 8).ok_or(Errno::EINVAL)?;
        let size = u32_at(body, 16).ok_or(Errno::EINVAL)?;
        let node = self.deps.nodes.get(header.nodeid).ok_or(Errno::ESTALE)?;
        match node.kind {
            NodeKind::Regular | NodeKind::Executable => {}
            NodeKind::Symlink => return Err(Errno::EINVAL),
            NodeKind::Directory | NodeKind::Gitlink | NodeKind::CommitRoot | NodeKind::ViewDir => {
                return Err(Errno::EISDIR);
            }
        }
        let trees = self.deps.trees.snapshot();
        let (entry, id) = self.file_entry(&trees, &node)?;
        let wanted = self.reply_len(entry.size(), offset, size);
        self.content(header.unique, &node, id, offset, wanted, reply, transport).inspect(|done| {
            if *done == Handled::Reply {
                self.deps.counters.add(Counter::SnapfsReadBytes, wanted as u64);
            }
        })
    }

    fn readlink(
        self: &Arc<Self>,
        header: &InHeader,
        reply: &mut Vec<u8>,
        transport: &Arc<dyn Transport>,
    ) -> Result<Handled, Errno> {
        let node = self.deps.nodes.get(header.nodeid).ok_or(Errno::ESTALE)?;
        if node.kind != NodeKind::Symlink {
            return Err(Errno::EINVAL);
        }
        let trees = self.deps.trees.snapshot();
        let (entry, id) = self.file_entry(&trees, &node)?;
        if entry.size() > SYMLINK_MAX {
            return Err(ENAMETOOLONG);
        }
        let wanted = usize::try_from(entry.size()).map_err(|_| Errno::EIO)?;
        self.content(header.unique, &node, id, 0, wanted, reply, transport)
    }

    /// Answer a request with `wanted` bytes of `id` from `offset`: from
    /// the store, straight into the reply buffer, or by parking it when
    /// the blob is absent.
    #[expect(clippy::too_many_arguments, reason = "one request, taken apart by its two callers")]
    fn content(
        self: &Arc<Self>,
        unique: u64,
        node: &Node,
        id: ContentId,
        offset: u64,
        wanted: usize,
        reply: &mut Vec<u8>,
        transport: &Arc<dyn Transport>,
    ) -> Result<Handled, Errno> {
        reply.clear();
        reply.resize(abi::OUT_HEADER_LEN + wanted, 0);
        if wanted > 0 {
            let blobs = self.deps.blobs.snapshot();
            match blobs.read_range(&id, offset, &mut reply[abi::OUT_HEADER_LEN..]) {
                Ok(read) if read == wanted => {}
                Err(error) if error.is_missing() => {
                    let size = u32::try_from(wanted).map_err(|_| Errno::EIO)?;
                    self.miss(unique, node, id, offset, size, transport);
                    return Ok(Handled::Parked);
                }
                // Damaged, or the tree record and the blob disagree on
                // the size: a short reply would read as zeros.
                Ok(_) | Err(_) => return Err(Errno::EIO),
            }
        }
        end_reply(reply, unique);
        Ok(Handled::Reply)
    }

    /// Hand a READ of an absent blob to the miss handler.
    fn miss(
        self: &Arc<Self>,
        unique: u64,
        node: &Node,
        id: ContentId,
        offset: u64,
        size: u32,
        transport: &Arc<dyn Transport>,
    ) {
        let nodes = &self.deps.nodes;
        // The directory the file was found in, then the one that lists
        // that directory: each only while its hint holds.
        let parent_tree = nodes
            .parent_of(node)
            .and_then(|dir| nodes.parent_of(&dir))
            .filter(|above| above.kind != NodeKind::ViewDir)
            .map(|above| above.tree);
        let (deadline, parked) = self.park(transport, (unique, id, offset, size), Instant::now());
        let miss = Miss {
            id,
            commit: node.commit,
            dir_tree: node.tree,
            parent_tree,
            deadline,
            key: abi::request_key(unique),
        };
        self.deps.misses.blob_missing(miss, parked);
    }

    /// Build and send the reply of a parked READ, on its own transport.
    fn finish_read(&self, read: &ParkedRead, outcome: MissOutcome) {
        self.forget_parked(read.key());
        let counters = &self.deps.counters;
        let size = read.size as usize;
        let mut payload = Vec::new();
        let result = match outcome {
            MissOutcome::Interrupted => {
                counters.inc(Counter::SnapfsMissInterrupted);
                Err(Errno::EINTR)
            }
            MissOutcome::Failed => {
                if Instant::now() >= read.deadline {
                    counters.inc(Counter::SnapfsMissTimeouts);
                }
                Err(Errno::EIO)
            }
            MissOutcome::Stored => {
                payload.resize(size, 0);
                let blobs = self.deps.blobs.snapshot();
                blobs.read_range(&read.id, read.offset, &mut payload).map_err(|_| Errno::EIO)
            }
            // The frame is shared with the other waiters of the blob; the
            // range is cut from it and nobody copies the blob. It is
            // served only as the content this READ asked for.
            MissOutcome::Frame(frame) => {
                payload.resize(size, 0);
                Frame::parse(&frame)
                    .ok()
                    .filter(|parsed| parsed.id() == read.id)
                    .and_then(|parsed| parsed.read_range(read.offset, &mut payload).ok())
                    .ok_or(Errno::EIO)
            }
        };
        let content = matches!(result, Ok(filled) if filled == size);
        let failure = |errno: Errno| {
            if errno == Errno::EIO {
                counters.inc(Counter::SnapfsEio);
            }
            read.transport.send(&[&OutHeader::error(read.unique, errno).encode()])
        };
        let sent = if content {
            let header = OutHeader::ok(read.unique, size).encode();
            match read.transport.send(&[&header, &payload]) {
                Ok(()) => {
                    counters.add(Counter::SnapfsReadBytes, size as u64);
                    Ok(())
                }
                // The kernel took no byte of a reply it finds malformed,
                // and its reader waits until one arrives: an error, then,
                // rather than nothing.
                Err(TransportError::Io(_)) => failure(Errno::EIO),
                gone => gone,
            }
        } else {
            failure(result.err().unwrap_or(Errno::EIO))
        };
        // The session may be gone, or the request was sent again by a
        // resend and is no longer in flight here: nobody to answer.
        if matches!(sent, Err(TransportError::NotInFlight)) {
            counters.inc(Counter::SnapfsReplyNotInFlight);
        }
    }

    /// Tell the kernel to drop its entry for a commit directory: called
    /// before the commit's trees leave the store (section 8.4). A
    /// notification may be written on any descriptor.
    ///
    /// A commit the kernel holds no entry for needs no notification: one
    /// that was never looked up in this view, or whose view directory the
    /// kernel forgot. The table's snapshot entry is marked invalidated
    /// once the kernel was told; nodes issued under it keep resolving.
    pub fn invalidate_commit(
        &self,
        view: View,
        commit: &Oid,
        transport: &dyn Transport,
    ) -> Result<(), SnapfsError> {
        let nodes = &self.deps.nodes;
        let Some(snapshot) = nodes.find_snapshot(view, commit) else { return Ok(()) };
        if let Some(parent) = nodes.view_dir(view) {
            let name = commit.to_hex();
            let length = abi::OUT_HEADER_LEN + INVAL_ENTRY_LEN + name.len() + 1;
            let header = OutHeader {
                len: u32::try_from(length).unwrap_or(u32::MAX),
                error: abi::notify::INVAL_ENTRY,
                unique: 0,
            };
            let mut body = [0u8; INVAL_ENTRY_LEN];
            body[..8].copy_from_slice(&parent.ino.to_le_bytes());
            body[8..12].copy_from_slice(&u32::try_from(name.len()).unwrap_or(0).to_le_bytes());
            match transport.send(&[&header.encode(), &body, &name, &[0]]) {
                // The kernel had no such entry: nothing to drop.
                Ok(()) | Err(TransportError::NotInFlight) => {}
                Err(error) => return Err(FuseError::Transport(error).into()),
            }
        }
        nodes.invalidate_snapshot(snapshot);
        Ok(())
    }
}

/// Whether an opcode the core does not distinguish changes the file
/// system: `EROFS` instead of `ENOSYS`. From `enum fuse_opcode` in the
/// kernel's `fuse.h`: SETATTR, SYMLINK, MKNOD, MKDIR, UNLINK, RMDIR,
/// RENAME, LINK, WRITE, SETXATTR, REMOVEXATTR, CREATE, FALLOCATE,
/// RENAME2, COPY_FILE_RANGE, TMPFILE.
const fn writes(opcode: u32) -> bool {
    matches!(opcode, 4 | 6 | 8..=13 | 16 | 21 | 24 | 35 | 43 | 45 | 47 | 51)
}

/// Serve requests from one transport until the session is gone: the body
/// of one request thread.
///
/// Per request: `recv`, [`Snapfs::handle`], `send` on the same transport.
/// A request whose reply is deferred (a READ parked on a missing blob)
/// sends nothing here. A send that fails with
/// [`TransportError::NotInFlight`] is counted and the loop goes on. There
/// is no stop flag: a thread blocked in `recv` cannot be woken, and a
/// drain does not need it to be (`crate::daemon`, "Drain").
///
/// Returns `Ok` when the session is gone, which is how a request thread
/// ends, and the error of any other failed read or write.
pub fn serve(fs: &Arc<Snapfs>, transport: &Arc<dyn Transport>) -> Result<(), TransportError> {
    let mut buffers = ThreadBuffers::new();
    // The request is read into its own buffer, so that `handle` can
    // borrow it beside the reply buffer.
    let mut request = std::mem::take(&mut buffers.request);
    loop {
        let length = match transport.recv(&mut request) {
            Ok(length) => length,
            Err(TransportError::SessionGone) => return Ok(()),
            Err(error) => return Err(error),
        };
        let Some(message) = request.get(..length) else { continue };
        if fs.handle(message, &mut buffers, transport) != Handled::Reply {
            continue;
        }
        match transport.send(&[&buffers.reply]) {
            Ok(()) => {}
            Err(TransportError::NotInFlight) => {
                fs.deps.counters.inc(Counter::SnapfsReplyNotInFlight);
            }
            Err(TransportError::SessionGone) => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

/// What the tests of this crate build a core from.
#[cfg(test)]
pub(crate) mod testing {
    use hr_api::event::MemorySink;
    use hr_fuse::HeapMem;
    use hr_fuse::fake::FakeKernel;

    use super::*;

    struct NoCommits;

    impl SnapshotCatalog for NoCommits {
        fn root_tree(&self, _commit: &Oid) -> Option<Oid> {
            None
        }
    }

    struct NoFetch;

    impl MissHandler for NoFetch {
        fn blob_missing(&self, _miss: Miss, read: ParkedRead) {
            read.complete(MissOutcome::Failed);
        }

        fn cancel(&self, _key: u64) {}
    }

    /// A core over empty stores in a fresh temporary directory, which
    /// the caller removes.
    pub(crate) fn snapfs(name: &str) -> (Arc<Snapfs>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("hr-snapfs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let deps = SnapfsDeps {
            trees: Arc::new(TreeStore::open(&dir.join("trees")).unwrap()),
            blobs: Arc::new(BlobStore::open(&dir.join("blobs")).unwrap()),
            nodes: NodeTable::open(Box::new(HeapMem::new(1 << 12)), 1, 16).unwrap(),
            catalog: Arc::new(NoCommits),
            misses: Arc::new(NoFetch),
            counters: Arc::new(Counters::new()),
            events: Arc::new(MemorySink::default()),
        };
        let negotiated = Negotiated {
            minor: 44,
            flags: abi::init_flags::REQUIRED,
            max_read: 1 << 20,
            max_pages: 256,
            max_background: 256,
            congestion_threshold: 192,
        };
        (Snapfs::new(deps, negotiated, SnapfsConfig::default()).unwrap(), dir)
    }

    /// Queue a READ, read it on descriptor `index` and park it.
    pub(crate) fn parked(
        fs: &Arc<Snapfs>,
        kernel: &Arc<FakeKernel>,
        index: usize,
        now: Instant,
    ) -> (u64, Instant, ParkedRead) {
        let unique = kernel.request(Opcode::Read, 1 << 60, &[0; 40]);
        let transport = kernel.transport(index);
        let mut buffers = ThreadBuffers::new();
        let len = transport.recv(&mut buffers.request).unwrap();
        let header = InHeader::parse(&buffers.request[..len]).unwrap();
        let read = (header.unique, ContentId::Blob(Oid::ZERO), 0, 4096);
        let (deadline, read) = fs.park(&transport, read, now);
        (unique, deadline, read)
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use hr_fuse::fake::FakeKernel;

    use super::testing::{parked, snapfs};
    use super::*;

    #[test]
    fn a_parked_read_ends_on_its_own_descriptor_or_not_at_all() {
        let (fs, dir) = snapfs("parked");
        let kernel = FakeKernel::new(3);
        let now = Instant::now();

        // An interrupt answers EINTR where the READ was read.
        let (interrupted, deadline, read) = parked(&fs, &kernel, 2, now);
        assert_eq!(deadline, now + Duration::from_secs(10));
        read.complete(MissOutcome::Interrupted);
        let reply = kernel.reply(interrupted).unwrap();
        assert_eq!((reply.header.error, reply.descriptor), (-Errno::EINTR.0, 2));

        // A drain writes nothing: the READ stays in flight for a resend.
        let (abandoned, _, read) = parked(&fs, &kernel, 1, now);
        assert_eq!(fs.parked_ages(now + Duration::from_secs(2))[0].age_ms, 2_000);
        read.abandon();
        assert!(kernel.reply(abandoned).is_none());
        assert_eq!((kernel.in_flight(), kernel.rejected()), (1, 0));
        assert!(fs.parked_ages(now).is_empty());

        // A handle that is lost answers EIO rather than nothing.
        let (dropped, _, read) = parked(&fs, &kernel, 0, now);
        drop(read);
        assert_eq!(kernel.reply(dropped).unwrap().header.error, -Errno::EIO.0);

        let counters = &fs.deps().counters;
        assert_eq!(counters.get(Counter::SnapfsMissParked), 3);
        assert_eq!(counters.get(Counter::SnapfsMissAbandoned), 1);
        assert_eq!(counters.get(Counter::SnapfsMissInterrupted), 1);
        // The lost handle is an EIO, and not one at the bound.
        assert_eq!(counters.get(Counter::SnapfsEio), 1);
        assert_eq!(counters.get(Counter::SnapfsMissTimeouts), 0);
        drop(fs);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_resent_read_keeps_the_time_it_has_waited() {
        let (fs, dir) = snapfs("ages");
        let kernel = FakeKernel::new(1);
        let now = Instant::now() + Duration::from_secs(60);
        // The holder had this READ parked for 7 s before the handover.
        let unique = kernel.request(Opcode::Read, 1 << 60, &[0; 40]);
        fs.seed_ages(&[RequestAge { key: unique, age_ms: 7_000 }], now);
        let transport = kernel.transport(0);
        let resent = (unique | abi::UNIQUE_RESEND, ContentId::Blob(Oid::ZERO), 0, 4096);
        let (deadline, read) = fs.park(&transport, resent, now);
        assert_eq!(deadline, now + Duration::from_secs(3));
        read.abandon();
        // The node of that READ is not in the table: the id is stale.
        let mut buffers = ThreadBuffers::new();
        let len = transport.recv(&mut buffers.request).unwrap();
        let request = buffers.request[..len].to_vec();
        assert_eq!(fs.handle(&request, &mut buffers, &transport), Handled::Reply);
        transport.send(&[&buffers.reply]).unwrap();
        assert_eq!(kernel.reply(unique).unwrap().header.error, -Errno::ESTALE.0);

        // A resent request that is answered at once drops its age.
        let lookup = kernel.lookup(1, b"name");
        let len = transport.recv(&mut buffers.request).unwrap();
        let mut request = buffers.request[..len].to_vec();
        let resent = lookup | abi::UNIQUE_RESEND;
        request[8..16].copy_from_slice(&resent.to_le_bytes());
        fs.seed_ages(&[RequestAge { key: lookup, age_ms: 1_000 }], now);
        assert_eq!(fs.parked_ages(now).len(), 1);
        assert_eq!(fs.handle(&request, &mut buffers, &transport), Handled::Reply);
        assert!(fs.parked_ages(now).is_empty());
        // An age whose request never came back goes at the next handover.
        fs.seed_ages(&[RequestAge { key: 77, age_ms: 0 }], now);
        fs.seed_ages(&[], now + Duration::from_secs(20));
        assert!(fs.parked_ages(now + Duration::from_secs(20)).is_empty());
        assert!(Snapfs::view_served(View {
            contract: hr_core::STAT_CONTRACT_VERSION,
            uid: 0,
            gid: 0
        }));
        assert!(!Snapfs::view_served(View { contract: 99, uid: 0, gid: 0 }));
        // Until the daemon names the owners of its user namespace every
        // owner is served; then only those, and the first map stays.
        let view = |uid, gid| View { contract: hr_core::STAT_CONTRACT_VERSION, uid, gid };
        assert!(fs.serves(view(1000, 1001)) && !fs.serves(View { contract: 99, ..view(0, 0) }));
        fs.serve_owners(hr_common::IdMap::one(0, 0));
        assert!(fs.serves(view(0, 0)));
        for (uid, gid) in [(1000, 1001), (0, 1), (1, 0), (65534, 65534)] {
            assert!(!fs.serves(view(uid, gid)), "{uid}:{gid}");
        }
        assert!(!fs.serves(View { contract: 99, ..view(0, 0) }));
        fs.serve_owners(hr_common::IdMap::all());
        assert!(!fs.serves(view(1000, 1001)));
        drop(fs);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_view_name_parses_as_its_text_form_does_and_never_otherwise() {
        let names: [&[u8]; 22] = [
            b"v1-0-0",
            b"v1-1000-1000",
            b"v4294967295-4294967295-4294967295",
            b"v0-0-0",
            b"v1-4294967296-0",
            b"v01-0-0",
            b"v1-00-0",
            b"v1-0-0-0",
            b"v1-0",
            b"v1--0",
            b"v-1-0-0",
            b"v+1-0-0",
            b"V1-0-0",
            b"1-0-0",
            b"v1-0-0 ",
            b" v1-0-0",
            b"v1-0-0\n",
            b"v1-0x10-0",
            b"v",
            b"",
            b"v1-0-",
            b"v99999999999-0-0",
        ];
        for name in names {
            let text = std::str::from_utf8(name).unwrap();
            assert_eq!(parse_view(name), View::from_str(text).ok(), "{text:?}");
        }
        // Every view the type can hold has a name that parses back.
        for (contract, uid, gid) in [(1, 0, 0), (1, 501, 20), (7, u32::MAX, 1), (0, 0, u32::MAX)] {
            let view = View { contract, uid, gid };
            assert_eq!(parse_view(view.to_string().as_bytes()), Some(view));
        }
        assert_eq!(parse_view(b"v1-\xff-0"), None);

        let commit = Oid::from_bytes([0xab; 20]);
        assert_eq!(parse_commit(&commit.to_hex()), Some(commit));
        // One commit has one directory name: git's upper case is not it.
        assert_eq!(parse_commit(&commit.to_hex().to_ascii_uppercase()), None);
        assert_eq!(parse_commit(&commit.to_hex()[..39]), None);
        assert_eq!(parse_commit(b"HEAD"), None);
    }

    #[test]
    fn the_wire_sizes_are_the_kernels() {
        let fields = root_fields().unwrap();
        assert_eq!((fields.ino, fields.mode, fields.uid, fields.gid), (1, 0o040_755, 0, 0));
        let mut out = Vec::new();
        put_attr(&mut out, &fields, true);
        assert_eq!(out.len(), abi::ATTR_LEN);
        out.clear();
        put_entry(&mut out, &Issued { ino: 1 << 61, fields, directory: true });
        assert_eq!(out.len(), abi::ENTRY_OUT_LEN);
        out.clear();
        put_no_entry(&mut out, abi::TIMEOUT_FOREVER_SECS);
        assert_eq!(out.len(), abi::ENTRY_OUT_LEN);
        assert_eq!(u64_at(&out, 0), Some(0));
        assert_eq!(u64_at(&out, 16), Some(u64::MAX));
        // sizeof(struct fuse_dirent) is 24; a name is padded to 8 bytes.
        for (name, padded) in [(&b"a"[..], 8), (b"12345678", 8), (b"123456789", 16)] {
            out.clear();
            put_dirent(&mut out, 7, 3, DT_DIR, name);
            assert_eq!(out.len(), DIRENT_LEN + padded);
            assert_eq!(u32_at(&out, 16), u32::try_from(name.len()).ok());
        }
        assert_eq!(DIRENT_LEN + abi::ENTRY_OUT_LEN, abi::DIRENTPLUS_LEN);
        // S_IFDIR, S_IFREG and S_IFLNK as DT_DIR, DT_REG and DT_LNK.
        let kinds = [Mode::Tree, Mode::Regular, Mode::Executable, Mode::Symlink, Mode::Gitlink];
        assert_eq!(kinds.map(|mode| dirent_type(mode.lstat_mode())), [4, 8, 8, 10, 4]);
        // Opcodes that change something are refused as a read-only file
        // system; the rest of the unknown ones are not implemented.
        assert!([4, 9, 10, 12, 16, 35, 45].into_iter().all(writes));
        assert!(![20, 25, 30, 31, 32, 33, 40, 46, 50, 52].into_iter().any(writes));
    }
}
