//! The fetcher: what to ask for, and what to do with the answer.
//!
//! The rules of the fetcher (architecture, section 5.5). The list is
//! the one of section 7.2 of `docs/design/02-crates-and-interfaces.md`,
//! with one difference: rule 3 is narrower here than its sentence
//! there ("A blob is fetched once, however many wait."), because a
//! segment stream that runs beside a miss batch can bring a blob a
//! second time. Section 7.2 does not say so yet. Each rule is a test
//! of this crate.
//!
//! 1. **Trees arrive eagerly.** [`Fetcher::ensure_snapshot`] makes at most
//!    two requests: a resolve when the root tree is unknown, and one
//!    closure delta with up to `hr_proto::MAX_HAVE_ROOTS` have roots.
//!    Every record is verified by the tree store against its git tree
//!    oid. The root is marked complete only after the stream's final
//!    message and a committed batch.
//! 2. **Blobs arrive on first read, with their neighbours.**
//!    [`Fetcher::request_blob`] queues a want and returns. A miss takes
//!    its neighbour set with it: absent blobs of the same directory, then
//!    of sibling directories, up to `neighbour_max_blobs` blobs or
//!    `neighbour_max_bytes` bytes. One batch goes out at once; misses
//!    that arrive meanwhile form the next batch. At most
//!    `hr_proto::MAX_BLOB_STREAMS` batches are in flight.
//! 3. **A blob is fetched once**, however many wait for it: no two miss
//!    batches ask for the same blob. A segment stream that runs beside
//!    a miss batch can bring the blob a second time (below).
//! 4. **The bulk switch counts, per commit.** Every want names the commit
//!    its file's node was first issued under ([`BlobWant::commit`]).
//!    After `bulk_after_batches` miss batches or `bulk_after_blobs`
//!    missed blobs of wants that name one commit, the fetcher moves that
//!    commit to a segment stream. No time window is involved.
//! 5. **Waits are bounded and failures are closed.** A want ends at its
//!    deadline with [`FetchError::Timeout`]. A frame that fails
//!    verification is never stored; the waiter gets
//!    [`FetchError::Corrupt`]. A blob the server does not hold is
//!    [`FetchError::NotOnServer`]. Nothing is remembered about a failure:
//!    the next read asks again.
//! 6. **No waiter waits for a sync.** A store batch is durable when its
//!    commit returns, and the commit syncs. A waiter is therefore
//!    completed as soon as its frame verifies, with the frame itself,
//!    shared ([`BlobOutcome::Unstored`]); the batch commit follows on the
//!    worker, and until it returns the fetcher answers further wants for
//!    the same blob with the same shared frame. Nobody copies a blob and
//!    a sync is never on a request path.
//! 7. **A full store still serves.** When the store is at its cap and
//!    nothing can be evicted, a missed blob is handed to the waiter
//!    without being stored ([`BlobOutcome::Unstored`]).
//! 8. **A wait can end without an answer.** [`Fetcher::cancel`] ends one
//!    want with [`FetchError::Cancelled`] (its reader was interrupted);
//!    [`Fetcher::shutdown`] ends every want with
//!    [`FetchError::Abandoned`] (snapfs is draining and the kernel will
//!    send the READs again). Neither stops a batch that is in flight
//!    from being verified and stored.
//!
//! How the rules are met, where the rule leaves a choice:
//!
//! - **What counts for the switch** (rule 4). A miss batch counts for
//!   every commit that one of its wants names; a missed blob is a want,
//!   not a neighbour, and counts once however many wait for it. The
//!   batch that would be number `bulk_after_batches + 1` of a commit, or
//!   the want that would be number `bulk_after_blobs + 1`, is not sent:
//!   the commit switches. From then on its wants wait for the segment
//!   stream, which hands each frame to its waiters as it verifies. When
//!   the stream has ended well the commit is whole and its count starts
//!   afresh; when it failed, the next want of the commit starts a new
//!   stream. One failure is not the server's: the node's store could
//!   not keep the stream (it is at its cap, or it refused a write).
//!   Another stream would bring the same bytes to the same store, so
//!   the commit's count starts afresh then too, and the wants that
//!   waited go into miss batches, which serve from memory (rule 7). A
//!   store that keeps refusing costs one stream each time the count
//!   crosses a threshold again. A miss batch that failed as a whole
//!   (the call failed, or
//!   the stream was cut or refused) gives its count back when it ends:
//!   nothing is remembered about a failure (rule 5), so reads of a
//!   server that is down do not add up to a bulk transfer.
//! - **Whose deadline** (rule 5). A want that waits for a segment
//!   stream waits for whichever stream of its commit runs, and that
//!   can be a prefetch, which has its caller's deadline. When the
//!   stream ends at that deadline the wants are not ended with it:
//!   the planner starts a stream of the commit for them, which has no
//!   deadline but theirs. The deadline of a stream is held by its
//!   sink, which refuses what arrives after it and tells the transport
//!   ([`FrameSink::deadline`]), which then waits no longer for the
//!   server. A miss batch has none: its waiters end at theirs.
//! - **Once, and where it does not hold** (rule 3). A want for a blob
//!   that is wanted, in flight in a miss batch or verified and not yet
//!   committed queues nothing, and a neighbour that is in one of these
//!   states is left out of a batch. An entry of the queue stands for
//!   its blob once: a blob that was queued, answered by another
//!   transfer and wanted again has two entries, and a batch takes it
//!   for one of them. A segment stream is not consulted:
//!   a READ is not made to wait for a stream that may take minutes, so
//!   a prefetch and a miss batch can both bring one blob. Each copy is
//!   verified; the store keeps both until a compaction drops one.
//! - **What a segment stream asks for.** The root of the commit, and as
//!   have roots the most recently completed roots below which the node
//!   holds every blob (checked against the store when the transfer
//!   starts, never remembered: an eviction must not turn a have root
//!   into a lie). Without one the stream is a checkpoint. A stream that
//!   breaks is resumed at its offset, a stream the server rewrote is
//!   started again, at most [`SEGMENT_CALLS`] calls in all.
//! - **Verification** (rules 5 and 6). A frame is checked by the blob
//!   batch that takes it (`BlobBatch::add_frame`: decoded and hashed
//!   against its id), or in memory when the batch does not take it:
//!   the store is full or failed, or the batch already holds a frame of
//!   that id. The last case is a stream that sends a frame twice, as
//!   every stream does that starts again after `StreamChanged`: the
//!   second copy is other bytes until it is hashed. No frame reaches a
//!   waiter unhashed. A frame that fails ends its transfer: what
//!   verified before it stands, every other blob of the transfer fails
//!   and is asked for again by the next read. A stream is also held to
//!   its final message: the records and aux frames a tree stream
//!   states, the frames and bytes a segment stream states.
//! - **A store that fails** (rule 7). A frame the store cannot take is
//!   served from memory like one a full store cannot take. The failure
//!   is counted (`fetch.failures`) and named in the transfer's event
//!   (field `store_error`), and a segment transfer or a prefetch during
//!   which a frame was not stored fails: it did not make the commit
//!   present.
//! - **The closure check** (rule 1). Before the tree batch commits, every
//!   tree a received record names must be among the received records or
//!   in the store already. The store only ever holds whole deltas, so
//!   this proves the closure at the cost of the delta, not of the tree.
//!
//! Threads: one planner thread forms batches; up to
//! `hr_proto::MAX_BLOB_STREAMS` worker threads call
//! [`Upstream::get_blobs`]; completions run on those threads. Lock order:
//! planner state, then waiter table; no lock is held across an upstream
//! call, a store commit or a completion.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use hr_api::config::FetchConfig;
use hr_api::event::{Event, EventSink, op};
use hr_common::durable::DurableError;
use hr_common::error::{Classify, ErrorKind};
use hr_common::{Counter, Counters};
use hr_core::{ContentId, Oid};
use hr_store::{
    BlobBatch, BlobCompaction, BlobStore, CompactOptions, Frame, ObjectId, StoreError, TreeBatch,
    TreeCompaction, TreeStore, TreeView,
};

use crate::closure::{Presence, listing};
use crate::frames::{FrameSplitter, SplitError};
use crate::neighbours::{Limits, Wanted, choose};
use crate::roots::Roots;
use crate::upstream::{
    BlobsDone, DeltaRequest, FrameSink, IngestState, RefQuery, Rejected, SegmentCursor,
    SegmentMode, TreeSink, Upstream, UpstreamError,
};

/// Segment streams that run at once for commits that crossed the bulk
/// threshold. They share the `hr_proto::MAX_BLOB_STREAMS` transfers of
/// the fetcher with the miss batches, so that two streams always stay
/// free for misses of other commits.
pub const MAX_BULK_STREAMS: usize = 2;

/// Calls one segment transfer may make: the first, and its resumes and
/// restarts. A resume after every break would have no bound on a link
/// that keeps breaking; the caller, or the next read, tries again.
pub const SEGMENT_CALLS: u64 = 4;

/// Stored bytes after which a segment transfer commits what it has, so
/// that a long transfer becomes readable and durable piece by piece. It
/// is the size hr-store compacts small segments into.
const BULK_COMMIT_BYTES: u64 = 32 << 20;

/// Blob segments without an index run at which a worker indexes them.
/// A batch leaves one segment, and a lookup searches every segment no
/// index run covers: without this a READ would cost one search per miss
/// batch the node ever made.
pub const MAINTAIN_AFTER_SEGMENTS: usize = 8;

/// The process the fetcher lives in, as events name it.
const PROCESS: &str = "snapfs";

/// Why a fetch failed. Every variant is terminal for the call; none is
/// remembered.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    /// The deadline passed. The request may still complete and publish.
    #[error("{what} was not on the node within the bound")]
    Timeout {
        /// What was waited for.
        what: String,
    },
    /// The server does not hold the object or does not know the commit.
    #[error("the server does not have {what}")]
    NotOnServer {
        /// What was asked for.
        what: String,
    },
    /// The server refuses the commit for lazy mounting.
    #[error("commit {commit} is refused for lazy mounting: {reason}")]
    Refused {
        /// The commit.
        commit: Oid,
        /// The server's reason.
        reason: String,
    },
    /// Something arrived that does not match its content address, or a
    /// stream ended early. Nothing of it was stored.
    #[error("received data failed verification: {0}")]
    Corrupt(String),
    /// The server call failed.
    #[error(transparent)]
    Upstream(#[from] UpstreamError),
    /// The node store failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The roots file failed.
    #[error(transparent)]
    Roots(#[from] DurableError),
    /// The store is at its hard cap and trees were needed: a create at a
    /// new commit fails (section 8.4).
    #[error("the node store is full: {0}")]
    StoreFull(String),
    /// A want named a commit whose tree closure is not complete on the
    /// node, so the fetcher cannot tell what the commit reaches.
    #[error("commit {commit} is not complete on the node")]
    UnknownCommit {
        /// The commit.
        commit: Oid,
    },
    /// The want was cancelled: its reader was interrupted.
    #[error("the wait was cancelled")]
    Cancelled,
    /// The fetcher was shut down for a drain. The READ behind the want
    /// must be left unanswered, not failed: the kernel sends it again.
    #[error("the fetcher is shutting down")]
    Abandoned,
    /// A transfer this want waited for failed in the node's store or
    /// roots file. Such an error holds a system error, which cannot be
    /// handed to a second waiter: this is its class, code and text.
    #[error("{message}")]
    Restated {
        /// The class of the error that was restated.
        kind: ErrorKind,
        /// Its code.
        code: &'static str,
        /// Its text.
        message: String,
    },
}

impl Classify for FetchError {
    fn kind(&self) -> ErrorKind {
        match self {
            FetchError::Timeout { .. } | FetchError::Cancelled | FetchError::Abandoned => {
                ErrorKind::Unavailable
            }
            FetchError::NotOnServer { .. } | FetchError::UnknownCommit { .. } => ErrorKind::Missing,
            FetchError::Refused { .. } | FetchError::StoreFull(_) => ErrorKind::Refused,
            FetchError::Corrupt(_) => ErrorKind::Corrupt,
            FetchError::Upstream(error) => error.kind(),
            FetchError::Store(error) if error.is_missing() => ErrorKind::Missing,
            FetchError::Store(error) if error.is_corrupt() => ErrorKind::Corrupt,
            FetchError::Store(_) => ErrorKind::Internal,
            FetchError::Roots(error) => error.kind(),
            FetchError::Restated { kind, .. } => *kind,
        }
    }

    fn code(&self) -> &'static str {
        match self {
            FetchError::Timeout { .. } => "fetch.timeout",
            FetchError::NotOnServer { .. } => "fetch.not_on_server",
            FetchError::Refused { .. } => "fetch.refused",
            FetchError::Corrupt(_) => "fetch.corrupt",
            FetchError::Upstream(error) => error.code(),
            FetchError::Store(_) => "fetch.store",
            FetchError::Roots(_) => "fetch.roots",
            FetchError::StoreFull(_) => "fetch.store_full",
            FetchError::UnknownCommit { .. } => "fetch.unknown_commit",
            FetchError::Cancelled => "fetch.cancelled",
            FetchError::Abandoned => "fetch.abandoned",
            FetchError::Restated { code, .. } => code,
        }
    }
}

/// The node store as the fetcher writes it. The fetcher is the store's
/// only writer; it lives in the snapfs process.
#[derive(Debug, Clone)]
pub struct FetchStores {
    /// Tree records.
    pub trees: Arc<TreeStore>,
    /// Blob frames.
    pub blobs: Arc<BlobStore>,
    /// Mountable commits.
    pub roots: Arc<Roots>,
}

/// One missing blob, with what the fetcher needs to choose neighbours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobWant {
    /// The content to fetch.
    pub id: ContentId,
    /// The commit the file's node was first issued under: the unit of the
    /// bulk switch (rule 4). snapfs always knows it: the node table keeps
    /// it for every node.
    pub commit: Oid,
    /// The tree that lists the blob: its absent siblings are the first
    /// neighbours.
    pub dir_tree: Oid,
    /// The tree that lists `dir_tree`: the absent blobs of its other
    /// subdirectories are the next neighbours. `None` stays within the
    /// directory.
    pub parent_tree: Option<Oid>,
}

/// How a wanted blob became readable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobOutcome {
    /// It is in the store.
    Stored,
    /// Here is the verified hr-store frame of the blob, as received:
    /// header and stored bytes (`hr_store::Frame::parse` reads it, and
    /// `Frame::read_range` cuts a READ's bytes from it). It is not in the
    /// store yet (its batch has not committed) or will not be (the store
    /// is full). Every waiter of the blob gets the same allocation.
    Unstored(Arc<[u8]>),
}

/// The completion of [`Fetcher::request_blob`].
pub type BlobCallback = Box<dyn FnOnce(Result<BlobOutcome, FetchError>) + Send + 'static>;

/// The result of [`Fetcher::ensure_snapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotReady {
    /// The commit's root tree.
    pub root_tree: Oid,
    /// Network requests this call made: 0, 1 or 2.
    pub net_requests: u64,
    /// Tree records fetched.
    pub trees_fetched: u64,
}

/// The result of [`Fetcher::prefetch_blobs`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrefetchReport {
    /// Network requests made.
    pub net_requests: u64,
    /// Blobs fetched.
    pub blobs_fetched: u64,
    /// Frame bytes received.
    pub wire_bytes: u64,
}

/// What [`Fetcher::maintain`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Maintenance {
    /// The tree store's tiered compaction.
    pub trees: TreeCompaction,
    /// The blob store's tiered compaction.
    pub blobs: BlobCompaction,
}

impl Maintenance {
    /// True if a compaction found damage it could not repair from
    /// another copy: a tree or a blob the node held is missing now.
    /// A missing blob is fetched again by its next read. A missing tree
    /// below a complete root is not: reads below it fail closed until
    /// the root's closure is fetched again.
    #[must_use]
    pub fn lost_data(&self) -> bool {
        self.trees.lost_trees > 0 || self.blobs.dropped_damaged > 0
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn blob_name(id: &ContentId) -> String {
    format!("blob {}", ObjectId::from(*id))
}

/// What a waiter is told when a server call failed.
fn failure_of(error: &UpstreamError) -> FetchError {
    match error {
        UpstreamError::Rejected(rejected) => FetchError::Corrupt(rejected.0.clone()),
        other => FetchError::Upstream(other.clone()),
    }
}

/// A failure of the node store, with a full disk named as what it is.
fn store_failure(error: StoreError) -> FetchError {
    match error {
        StoreError::Io { ref source, .. } if source.kind() == std::io::ErrorKind::StorageFull => {
            FetchError::StoreFull(error.to_string())
        }
        other => FetchError::Store(other),
    }
}

/// One want that waits for a batch, as queued.
#[derive(Debug, Clone, Copy)]
struct Queued {
    id: ContentId,
    commit: Oid,
    dir_tree: Oid,
    parent_tree: Option<Oid>,
    /// The want waited for a segment stream that the node's store
    /// could not keep: it goes into a miss batch whatever the commit's
    /// count says, so that it ends there and is not handed from stream
    /// to stream.
    batch_only: bool,
}

/// The miss count of one commit (rule 4).
#[derive(Debug, Default)]
struct CommitMisses {
    /// Miss batches that held a want of this commit.
    batches: u32,
    /// Wants of this commit that went into a miss batch.
    blobs: u32,
    /// The commit crossed a threshold: its wants wait for a segment
    /// stream.
    switched: bool,
    /// A segment stream for the commit waits for a free transfer.
    queued: bool,
    /// Segment transfers running for the commit, whoever started them.
    streams: u32,
}

/// Work for a worker thread.
enum Job {
    /// One miss batch: the ids to ask for, and what the batch counted
    /// for the bulk switch (a commit and its wants in the batch), to be
    /// given back if the batch fails.
    Batch(Vec<ContentId>, Vec<(Oid, u32)>),
    /// The segment stream of a commit that switched.
    Bulk(Oid),
}

/// The planner state: the first lock.
#[derive(Default)]
struct Plan {
    /// Wants that wait for a batch, oldest first.
    queue: VecDeque<Queued>,
    /// Transfers that run on workers: miss batches and segment streams.
    in_flight: usize,
    /// Segment streams among them.
    bulk_running: usize,
    commits: HashMap<Oid, CommitMisses>,
    /// Commits that switched and whose stream has not started.
    bulk_waiting: VecDeque<Oid>,
    /// The way to the workers; `None` before the first miss and after
    /// shutdown.
    jobs: Option<Sender<Job>>,
    planner: Option<JoinHandle<()>>,
}

struct Waiter {
    key: u64,
    deadline: Instant,
    done: BlobCallback,
}

/// A blob that is wanted or in flight.
#[derive(Default)]
struct Slot {
    /// True while an entry of the queue stands for this blob and the
    /// planner has not taken it. An entry that finds this false is
    /// stale: the blob it was queued for was answered meanwhile, and
    /// whoever wants it now has an entry or a transfer of its own.
    queued: bool,
    /// The want, while the blob waits for the segment stream of the
    /// want's commit; `None` while it waits for a miss batch or is in
    /// one.
    bulk: Option<Queued>,
    waiters: Vec<Waiter>,
}

impl Slot {
    /// True if the blob waits for the segment stream of `commit`.
    fn waits_for(&self, commit: &Oid) -> bool {
        self.bulk.is_some_and(|want| want.commit == *commit)
    }
}

/// The waiter table: the second lock.
#[derive(Default)]
struct Table {
    /// Every blob that is wanted or in flight.
    slots: HashMap<ContentId, Slot>,
    /// The blob each request key waits for.
    by_key: HashMap<u64, ContentId>,
    /// Verified frames whose batch has not committed: what a want for
    /// one of them is answered with (rule 6). The intake that put a
    /// frame here takes it out when it commits or is dropped.
    pending: HashMap<ContentId, Arc<[u8]>>,
    /// Every waiter's deadline, soonest first. An entry whose waiter is
    /// gone is dropped when it comes up.
    deadlines: BinaryHeap<Reverse<(Instant, u64)>>,
}

impl Table {
    fn add_waiter(&mut self, id: ContentId, waiter: Waiter) {
        self.by_key.insert(waiter.key, id);
        self.deadlines.push(Reverse((waiter.deadline, waiter.key)));
        if let Some(slot) = self.slots.get_mut(&id) {
            slot.waiters.push(waiter);
        }
    }

    /// Takes a blob out of the table with whoever waits for it.
    fn take(&mut self, id: &ContentId) -> Vec<Waiter> {
        let waiters = self.slots.remove(id).map(|slot| slot.waiters).unwrap_or_default();
        for waiter in &waiters {
            self.by_key.remove(&waiter.key);
        }
        waiters
    }

    /// Takes the waiters of one request key, leaving the blob wanted.
    fn take_key(&mut self, key: u64) -> Option<(ContentId, Vec<Waiter>)> {
        let id = self.by_key.remove(&key)?;
        let slot = self.slots.get_mut(&id)?;
        let (gone, kept) = std::mem::take(&mut slot.waiters)
            .into_iter()
            .partition::<Vec<Waiter>, _>(|waiter| waiter.key == key);
        slot.waiters = kept;
        Some((id, gone))
    }

    /// Takes every waiter whose deadline has passed, and says when the
    /// next one is due.
    fn expire(&mut self, now: Instant) -> (Vec<(ContentId, Waiter)>, Option<Instant>) {
        let mut expired = Vec::new();
        while let Some(Reverse((deadline, key))) = self.deadlines.peek().copied() {
            if deadline > now {
                return (expired, Some(deadline));
            }
            self.deadlines.pop();
            // A waiter that was answered or cancelled has no key left.
            let still_waits =
                self.by_key.get(&key).and_then(|id| self.slots.get(id)).is_some_and(|slot| {
                    slot.waiters.iter().any(|w| w.key == key && w.deadline <= now)
                });
            if still_waits && let Some((id, waiters)) = self.take_key(key) {
                expired.extend(waiters.into_iter().map(|waiter| (id, waiter)));
            }
        }
        (expired, None)
    }
}

/// Closure deltas and segment streams that are running, for
/// [`Fetcher::roots_in_use`], and the commits whose closure is being
/// fetched, so that two callers share one fetch.
#[derive(Default)]
struct Transfers {
    next: u64,
    running: Vec<(u64, Vec<Oid>)>,
    ensuring: HashSet<Oid>,
}

struct Shared {
    upstream: Arc<dyn Upstream>,
    stores: FetchStores,
    config: FetchConfig,
    counters: Arc<Counters>,
    events: Arc<dyn EventSink>,
    plan: Mutex<Plan>,
    /// Wakes the planner: a new want, a finished transfer, shutdown.
    /// Waited on with `plan`.
    wake: Condvar,
    table: Mutex<Table>,
    transfers: Mutex<Transfers>,
    /// Signalled when a closure fetch ends. Waited on with `transfers`.
    ensured: Condvar,
    stopped: AtomicBool,
    /// The byte cap of the tree and blob stores; `u64::MAX` is none.
    store_limit: AtomicU64,
    /// True while a thread compacts the stores: one at a time.
    maintaining: AtomicBool,
}

/// Names the roots a transfer depends on while it runs.
struct InUse<'a> {
    shared: &'a Shared,
    id: u64,
}

impl Drop for InUse<'_> {
    fn drop(&mut self) {
        lock(&self.shared.transfers).running.retain(|(id, _)| *id != self.id);
    }
}

/// Marks a commit as being ensured by this thread.
struct Ensuring<'a> {
    shared: &'a Shared,
    commit: Oid,
}

impl Drop for Ensuring<'_> {
    fn drop(&mut self) {
        lock(&self.shared.transfers).ensuring.remove(&self.commit);
        self.shared.ensured.notify_all();
    }
}

/// What one transfer received.
#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    /// Bytes of the frame stream received, whole frames or not.
    wire_bytes: u64,
    /// Content bytes of the frames that verified.
    content_bytes: u64,
    /// Frames committed to the store.
    stored: u64,
}

/// Where a verified frame is.
enum Held {
    /// In the store already: another transfer brought it.
    Stored,
    /// In this transfer: in its uncommitted batch, or in memory only.
    Here,
}

/// The receiving end of a frame stream: a miss batch, a segment stream
/// or the aux part of a tree stream. It verifies each frame, hands it to
/// whoever waits, and keeps a blob batch that it commits afterwards.
struct Intake<'a> {
    shared: &'a Shared,
    splitter: FrameSplitter,
    /// `None` when the store is full or refused a write: frames are then
    /// verified in memory and served unstored (rule 7).
    batch: Option<BlobBatch<'a>>,
    /// A miss batch: the ids asked for and not answered yet. `None`
    /// takes any frame.
    expected: Option<HashSet<ContentId>>,
    /// A segment stream: the contents the node lacked when it began.
    absent: Option<HashSet<ContentId>>,
    /// A segment stream: the commit whose wants wait for it.
    bulk_commit: Option<Oid>,
    /// A bound after which the transfer is given up: this sink takes
    /// nothing after it, and a transport stops waiting at it
    /// ([`FrameSink::deadline`]).
    deadline: Option<Instant>,
    /// The sink refused a piece because the deadline had passed.
    timed_out: bool,
    /// Ids this intake put into the table's pending frames.
    in_memory: Vec<ContentId>,
    /// Stored bytes in the batch.
    uncommitted: u64,
    uncommitted_frames: u64,
    /// Frames of the stream so far, counted from its first byte: what
    /// the stream's final message is held to.
    stream_frames: u64,
    /// Frames that verified and that this intake did not get into the
    /// store: there was no batch, or the batch that held them was lost.
    unstored: u64,
    tally: Tally,
    /// The first failure of the node store: for the transfer's result
    /// and its event.
    store_error: Option<StoreError>,
}

impl<'a> Intake<'a> {
    fn new(shared: &'a Shared) -> Intake<'a> {
        let mut intake = Intake {
            shared,
            splitter: FrameSplitter::default(),
            batch: None,
            expected: None,
            absent: None,
            bulk_commit: None,
            deadline: None,
            timed_out: false,
            in_memory: Vec::new(),
            uncommitted: 0,
            uncommitted_frames: 0,
            stream_frames: 0,
            unstored: 0,
            tally: Tally::default(),
            store_error: None,
        };
        intake.open_batch();
        intake
    }

    /// Starts a blob batch, unless the store is full (rule 7). A store
    /// that cannot start one has failed.
    fn open_batch(&mut self) {
        self.batch = None;
        if self.shared.store_full() {
            return;
        }
        match self.shared.stores.blobs.batch() {
            Ok(batch) => self.batch = Some(batch),
            Err(error) => self.store_failed(error),
        }
    }

    /// Notes a failure of the node store. What the batch held is lost
    /// to the store, not to the waiters: from here on frames are
    /// verified in memory.
    fn store_failed(&mut self, error: StoreError) {
        self.shared.counters.inc(Counter::FetchFailures);
        self.batch = None;
        self.unstored += std::mem::take(&mut self.uncommitted_frames);
        self.uncommitted = 0;
        self.store_error.get_or_insert(error);
    }

    /// Ends the transfer when its deadline has passed.
    fn check_deadline(&mut self) -> Result<(), Rejected> {
        if self.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            self.timed_out = true;
            return Err(Rejected("the deadline passed".to_owned()));
        }
        Ok(())
    }

    /// True if a call that failed with `error` ended at the deadline of
    /// the transfer: this sink refused a piece that came after it, or
    /// the transport stopped waiting for the server at it.
    fn out_of_time(&self, error: &UpstreamError) -> bool {
        self.timed_out
            || (matches!(error, UpstreamError::Timeout(_))
                && self.deadline.is_some_and(|deadline| Instant::now() >= deadline))
    }

    /// Verifies a frame and puts it into the batch when there is one.
    /// Whatever the result says is held was hashed against its id: by
    /// the batch that took it, by the store that holds it, or here.
    fn verify(&mut self, frame: &Frame<'_>, bytes: &[u8]) -> Result<Held, String> {
        let id = frame.id();
        let refused = |error: &dyn std::fmt::Display| format!("{}: {error}", blob_name(&id));
        if let Some(batch) = &mut self.batch {
            match batch.add_frame(bytes) {
                Ok(true) => {
                    self.uncommitted += bytes.len() as u64;
                    self.uncommitted_frames += 1;
                    return Ok(Held::Here);
                }
                // The store holds the blob: these bytes are not needed.
                Ok(false) if self.shared.stores.blobs.contains(&id) => return Ok(Held::Stored),
                // The batch holds a frame of this id and did not look
                // at this one (a stream that sends a frame twice, as a
                // stream that starts again does). These bytes may go to
                // a waiter, so they are hashed here.
                Ok(false) => {
                    return frame
                        .verify_content()
                        .map(|()| Held::Here)
                        .map_err(|error| refused(&error));
                }
                Err(StoreError::InvalidFrame(error)) => return Err(refused(&error)),
                Err(error) => self.store_failed(error),
            }
        }
        frame.verify_content().map_err(|error| refused(&error))?;
        self.unstored += 1;
        Ok(Held::Here)
    }

    fn frame(&mut self, frame: &Frame<'_>, bytes: &[u8]) -> Result<(), Rejected> {
        let id = frame.id();
        if let Some(expected) = &mut self.expected
            && !expected.remove(&id)
        {
            return Err(Rejected(format!(
                "the server sent {}, which the batch did not ask for or already got",
                blob_name(&id)
            )));
        }
        let held = match self.verify(frame, bytes) {
            Ok(held) => held,
            Err(reason) => {
                self.shared.counters.inc(Counter::FetchVerifyFailures);
                let waiters = lock(&self.shared.table).take(&id);
                for waiter in waiters {
                    (waiter.done)(Err(FetchError::Corrupt(reason.clone())));
                }
                return Err(Rejected(reason));
            }
        };
        self.stream_frames += 1;
        self.tally.content_bytes += frame.real_len();
        if let Some(absent) = &mut self.absent {
            absent.remove(&id);
        }
        match held {
            Held::Stored => {
                let waiters = lock(&self.shared.table).take(&id);
                for waiter in waiters {
                    (waiter.done)(Ok(BlobOutcome::Stored));
                }
            }
            Held::Here => {
                // A miss batch keeps every frame for a want that comes
                // before its commit; a segment stream only frames that
                // are waited for, so that it does not copy a whole tree.
                let keep = self.expected.is_some();
                let mut table = lock(&self.shared.table);
                let waiters = table.take(&id);
                let shared_frame = (keep || !waiters.is_empty()).then(|| {
                    let frame: Arc<[u8]> = Arc::from(bytes);
                    table.pending.insert(id, Arc::clone(&frame));
                    self.in_memory.push(id);
                    frame
                });
                drop(table);
                if let Some(frame) = shared_frame {
                    for waiter in waiters {
                        (waiter.done)(Ok(BlobOutcome::Unstored(Arc::clone(&frame))));
                    }
                }
            }
        }
        if self.bulk_commit.is_some() && self.uncommitted >= BULK_COMMIT_BYTES {
            // A failed commit is kept in `store_error`; the stream goes
            // on and serves from memory.
            self.commit();
            self.open_batch();
        }
        Ok(())
    }

    /// Lets go of the frames this intake kept in memory: they are in
    /// the store now, or they will be fetched again.
    fn forget_pending(&mut self) {
        if self.in_memory.is_empty() {
            return;
        }
        let mut table = lock(&self.shared.table);
        for id in self.in_memory.drain(..) {
            table.pending.remove(&id);
        }
    }

    /// Commits the batch. Whatever the result, the frames this intake
    /// kept in memory are let go. A store that refuses the commit has
    /// failed (`store_error`), and the batch's frames are not stored.
    fn commit(&mut self) {
        let result = match self.batch.take() {
            Some(batch) => batch.commit().map(|_| ()),
            None => Ok(()),
        };
        self.forget_pending();
        match result {
            Ok(()) => {
                let frames = std::mem::take(&mut self.uncommitted_frames);
                self.uncommitted = 0;
                self.tally.stored += frames;
                self.shared.counters.add(Counter::FetchBlobs, frames);
                if let Some(commit) = self.bulk_commit {
                    self.shared.sweep_bulk(&commit);
                }
            }
            Err(error) => self.store_failed(error),
        }
    }

    /// Ends a miss batch: tells every blob that did not arrive why, and
    /// commits what did. Returns what the batch received, its failure
    /// as a whole, if it had one, and the failure of the node store, if
    /// it had one.
    fn finish_batch(
        mut self,
        result: Result<BlobsDone, UpstreamError>,
    ) -> (Tally, Option<FetchError>, Option<StoreError>) {
        let mut remaining = self.expected.take().unwrap_or_default();
        // Each blob that did not arrive, with what its waiters are told.
        let mut failed: Vec<(ContentId, FetchError)> = Vec::new();
        let mut batch_error = None;
        match result {
            Ok(_) if self.splitter.held() > 0 => {
                self.shared.counters.inc(Counter::FetchVerifyFailures);
                let reason = "the batch ended inside a frame".to_owned();
                batch_error = Some(FetchError::Corrupt(reason.clone()));
                failed
                    .extend(remaining.drain().map(|id| (id, FetchError::Corrupt(reason.clone()))));
            }
            Ok(done) => {
                for id in done.missing {
                    if remaining.remove(&id) {
                        failed.push((id, FetchError::NotOnServer { what: blob_name(&id) }));
                    }
                }
                for id in remaining.drain() {
                    let reason =
                        format!("the server sent neither {} nor its absence", blob_name(&id));
                    batch_error.get_or_insert_with(|| FetchError::Corrupt(reason.clone()));
                    failed.push((id, FetchError::Corrupt(reason)));
                }
            }
            Err(error) => {
                batch_error = Some(failure_of(&error));
                failed.extend(remaining.drain().map(|id| (id, failure_of(&error))));
            }
        }
        if batch_error.is_some() {
            self.shared.counters.inc(Counter::FetchFailures);
        }
        self.commit();
        let mut table = lock(&self.shared.table);
        let ended: Vec<(Vec<Waiter>, FetchError)> =
            failed.into_iter().map(|(id, error)| (table.take(&id), error)).collect();
        drop(table);
        for (waiters, error) in ended {
            for waiter in waiters {
                (waiter.done)(Err(restate(&error)));
            }
        }
        (self.tally, batch_error, self.store_error.take())
    }
}

impl Drop for Intake<'_> {
    /// A transfer that ends without its commit (a tree stream that
    /// failed) keeps nothing: its batch is dropped unwritten, and the
    /// frames it kept for wants are let go, so that the next read asks
    /// the server again (rule 5).
    fn drop(&mut self) {
        self.forget_pending();
    }
}

impl FrameSink for Intake<'_> {
    fn frames(&mut self, piece: &[u8]) -> Result<(), Rejected> {
        self.check_deadline()?;
        self.tally.wire_bytes += piece.len() as u64;
        let mut splitter = std::mem::take(&mut self.splitter);
        let result = splitter.push(piece, |frame, bytes| self.frame(frame, bytes));
        self.splitter = splitter;
        match result {
            Ok(()) => Ok(()),
            Err(SplitError::Consumer(rejected)) => Err(rejected),
            Err(SplitError::Damaged(error)) => {
                self.shared.counters.inc(Counter::FetchVerifyFailures);
                Err(Rejected(format!("a frame was damaged in transit: {error}")))
            }
            Err(SplitError::Overstated { stored_len, content_len }) => {
                self.shared.counters.inc(Counter::FetchVerifyFailures);
                Err(Rejected(format!(
                    "a frame header states {stored_len} stored bytes for {content_len} bytes \
                     of content, more than a frame can have"
                )))
            }
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
}

/// The receiving end of a `GetTrees` stream.
struct TreeIntake<'a> {
    batch: TreeBatch<'a>,
    /// The aux part. It also holds the deadline of the whole stream,
    /// records included, and whether it passed.
    aux: Intake<'a>,
    /// The trees whose records arrived.
    received: HashSet<Oid>,
    /// The trees those records name.
    named: HashSet<Oid>,
    records: u64,
    wire_bytes: u64,
    /// A failure of the node store, which is not the server's fault.
    store_error: Option<StoreError>,
}

impl TreeSink for TreeIntake<'_> {
    fn record(&mut self, record: &[u8]) -> Result<(), Rejected> {
        self.aux.check_deadline()?;
        match self.batch.add(record) {
            Ok(_) => {}
            Err(
                error @ (StoreError::HashMismatch { .. }
                | StoreError::InvalidRecord(_)
                | StoreError::Conflict { .. }),
            ) => {
                self.aux.shared.counters.inc(Counter::FetchVerifyFailures);
                return Err(Rejected(format!("a tree record was refused: {error}")));
            }
            Err(error) => {
                let reason = format!("the node store failed: {error}");
                self.store_error = Some(error);
                return Err(Rejected(reason));
            }
        }
        // The batch checked the record in full; this view only lists it.
        let view = TreeView::parse(record)
            .map_err(|error| Rejected(format!("a tree record was refused: {error}")))?;
        let listed = listing(&view)
            .map_err(|error| Rejected(format!("a tree record was refused: {error}")))?;
        self.received.insert(view.oid());
        self.named.extend(listed.subtrees);
        self.records += 1;
        self.wire_bytes += record.len() as u64;
        Ok(())
    }

    fn aux_frames(&mut self, piece: &[u8]) -> Result<(), Rejected> {
        self.wire_bytes += piece.len() as u64;
        self.aux.frames(piece)
    }

    fn deadline(&self) -> Option<Instant> {
        self.aux.deadline
    }
}

impl Shared {
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// True when the stores are at their cap (rule 7).
    fn store_full(&self) -> bool {
        let limit = self.store_limit.load(Ordering::Relaxed);
        limit != u64::MAX
            && self.stores.blobs.stats().file_bytes.saturating_add(self.stores.trees.stats().bytes)
                >= limit
    }

    /// Merges the young, small files of both stores (hr-store rule 10:
    /// the cost follows what was added). `None` when another thread is
    /// at it.
    fn maintain(&self) -> Option<Result<Maintenance, StoreError>> {
        if self.maintaining.swap(true, Ordering::AcqRel) {
            return None;
        }
        let compact = || {
            Ok(Maintenance {
                trees: self.stores.trees.compact_tiered()?,
                blobs: self.stores.blobs.compact_tiered(&CompactOptions::default())?,
            })
        };
        let result = compact();
        self.maintaining.store(false, Ordering::Release);
        if result.as_ref().map_or(true, Maintenance::lost_data) {
            self.counters.inc(Counter::FetchFailures);
        }
        Some(result)
    }

    /// Runs the maintenance when enough segments wait for an index. On a
    /// worker, after a transfer: never on the path of a read or a create.
    ///
    /// A transfer that finds another thread at the upkeep leaves it to
    /// that thread. So the thread looks again when its pass is done:
    /// the segments that came during the pass can be due already, and
    /// no later transfer may come to notice. A pass that failed (it is
    /// counted) or that wrote no index is not repeated: the next
    /// transfer tries again.
    fn maintain_if_due(&self) {
        while self.stores.blobs.stats().unindexed_segments >= MAINTAIN_AFTER_SEGMENTS
            && !self.store_full()
        {
            if !matches!(self.maintain(), Some(Ok(done)) if done.blobs.index_rebuilt) {
                return;
            }
        }
    }

    fn use_roots(&self, roots: Vec<Oid>) -> InUse<'_> {
        let mut transfers = lock(&self.transfers);
        let id = transfers.next;
        transfers.next += 1;
        transfers.running.push((id, roots));
        InUse { shared: self, id }
    }

    fn emit(
        &self,
        operation: &str,
        started: Instant,
        commit: Option<&Oid>,
        counters: &[(Counter, u64)],
        ended: Ended<'_>,
    ) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| u64::try_from(since.as_nanos()).unwrap_or(u64::MAX));
        let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let mut event = Event::ok(PROCESS, operation, now, elapsed);
        event.commit = commit.map(ToString::to_string);
        event.counters = counters
            .iter()
            .filter(|(_, amount)| *amount > 0)
            .map(|(counter, amount)| (counter.name().to_owned(), *amount))
            .collect::<BTreeMap<_, _>>();
        if let Some(reason) = ended.reason {
            event.fields.insert("reason".to_owned(), serde_json::Value::from(reason));
        }
        // A store that failed while the transfer was served from memory
        // is a fallback, and a fallback is never silent.
        if let Some(error) = ended.store_error {
            let text = store_failure(error).to_string();
            event.fields.insert("store_error".to_owned(), serde_json::Value::from(text));
        }
        let event = match ended.error {
            Some(error) => event.failed(error),
            None => event,
        };
        self.events.emit(&event);
    }

    // ----- Misses: the planner and its workers -----

    /// Starts the planner and the workers. The caller holds the plan.
    fn start_threads(self: &Arc<Self>, plan: &mut Plan) -> std::io::Result<()> {
        if plan.jobs.is_some() {
            return Ok(());
        }
        let (jobs, work) = channel::<Job>();
        let work = Arc::new(Mutex::new(work));
        for number in 0..hr_proto::MAX_BLOB_STREAMS {
            let shared = Arc::clone(self);
            let work = Arc::clone(&work);
            std::thread::Builder::new()
                .name(format!("hr-fetch-worker-{number}"))
                .spawn(move || shared.work(&work))?;
        }
        let shared = Arc::clone(self);
        plan.planner = Some(
            std::thread::Builder::new()
                .name("hr-fetch-planner".to_owned())
                .spawn(move || shared.run_planner())?,
        );
        plan.jobs = Some(jobs);
        Ok(())
    }

    fn work(&self, jobs: &Mutex<Receiver<Job>>) {
        loop {
            // The guard is held while waiting: one idle worker waits for
            // the channel, the others for the guard.
            let job = lock(jobs).recv();
            let Ok(job) = job else { return };
            let bulk = matches!(job, Job::Bulk(_));
            match job {
                Job::Batch(ids, counted) => self.run_batch(&ids, &counted),
                Job::Bulk(commit) => {
                    let _ = self.transfer_segments(&commit, None, "miss", true);
                }
            }
            let mut plan = lock(&self.plan);
            plan.in_flight -= 1;
            if bulk {
                plan.bulk_running -= 1;
            }
            drop(plan);
            self.wake.notify_all();
        }
    }

    fn run_planner(&self) {
        let mut plan = lock(&self.plan);
        while !self.stopped() {
            let now = Instant::now();
            let (expired, next_deadline) = lock(&self.table).expire(now);
            if !expired.is_empty() {
                drop(plan);
                for (id, waiter) in expired {
                    self.counters.inc(Counter::FetchWaitTimeouts);
                    (waiter.done)(Err(FetchError::Timeout { what: blob_name(&id) }));
                }
                plan = lock(&self.plan);
                continue;
            }
            if self.start_streams(&mut plan) {
                continue;
            }
            if plan.in_flight < hr_proto::MAX_BLOB_STREAMS && !plan.queue.is_empty() {
                let (wants, counted, stored) = self.take_wants(&mut plan);
                if wants.is_empty() && stored.is_empty() {
                    continue;
                }
                // The transfer is counted before the lock is let go, so
                // that a fifth cannot start meanwhile.
                if !wants.is_empty() {
                    plan.in_flight += 1;
                }
                drop(plan);
                for waiter in stored {
                    (waiter.done)(Ok(BlobOutcome::Stored));
                }
                if wants.is_empty() {
                    plan = lock(&self.plan);
                    continue;
                }
                let neighbours = self.neighbours_of(&wants);
                plan = lock(&self.plan);
                self.send_batch(&mut plan, &wants, neighbours, &counted);
                continue;
            }
            plan = match next_deadline {
                Some(deadline) => self
                    .wake
                    .wait_timeout(plan, deadline.saturating_duration_since(now))
                    .map_or_else(|poisoned| poisoned.into_inner().0, |(plan, _)| plan),
                None => self.wake.wait(plan).unwrap_or_else(PoisonError::into_inner),
            };
        }
    }

    /// Starts the segment streams that wait, as far as transfers are
    /// free. True if one was started.
    fn start_streams(&self, plan: &mut Plan) -> bool {
        let mut started = false;
        while plan.in_flight < hr_proto::MAX_BLOB_STREAMS && plan.bulk_running < MAX_BULK_STREAMS {
            let Some(commit) = plan.bulk_waiting.pop_front() else { break };
            let Some(misses) = plan.commits.get_mut(&commit) else { continue };
            misses.queued = false;
            let sent = plan.jobs.as_ref().is_some_and(|jobs| jobs.send(Job::Bulk(commit)).is_ok());
            if !sent {
                break;
            }
            if let Some(misses) = plan.commits.get_mut(&commit) {
                misses.streams += 1;
            }
            plan.in_flight += 1;
            plan.bulk_running += 1;
            started = true;
        }
        started
    }

    /// Takes the wants of the next miss batch off the queue and applies
    /// the bulk switch (rule 4). Wants of a commit that switched are
    /// left to its segment stream. Returns the wants, what the batch
    /// counted for the switch (each commit with its wants in the batch),
    /// and the waiters of wants whose blob is in the store by now: the
    /// caller answers them when it holds no lock.
    fn take_wants(&self, plan: &mut Plan) -> (Vec<Queued>, Vec<(Oid, u32)>, Vec<Waiter>) {
        let most = usize::try_from(self.config.neighbour_max_blobs).unwrap_or(usize::MAX).max(1);
        // With a full store nothing a stream brought would stay: every
        // miss is then served from a batch, unstored (rule 7), and the
        // switch does not count. The same holds for a want that a
        // stream the store could not keep gave back.
        let full = self.store_full();
        let mut table = lock(&self.table);
        let mut wants = Vec::new();
        let mut counted: Vec<(Oid, u32)> = Vec::new();
        let mut stored = Vec::new();
        while wants.len() < most {
            let Some(want) = plan.queue.pop_front() else { break };
            // An entry stands for the blob once. When another transfer
            // answered the want (a segment stream, the aux part of a
            // tree stream) the entry is stale, and a later want of the
            // same blob has an entry of its own: the first of the two
            // takes the blob, the other finds it taken. So one batch
            // never asks for a blob twice, and a batch never asks for
            // a blob another transfer is fetching (rule 3).
            let Some(slot) = table.slots.get_mut(&want.id).filter(|slot| slot.queued) else {
                continue;
            };
            slot.queued = false;
            if slot.waiters.is_empty() {
                // Left by every waiter: nothing to fetch.
                table.slots.remove(&want.id);
                continue;
            }
            // Stored while the want waited in the queue: a segment
            // stream brought the blob when nobody waited for it yet,
            // and has committed it since. Nothing to fetch either, and
            // nothing to count: when the stream ended well the commit's
            // count started afresh, and this want would be the first
            // of a new round of miss batches for a commit that is
            // whole.
            if self.stores.blobs.contains(&want.id) {
                stored.extend(table.take(&want.id));
                continue;
            }
            if full || want.batch_only {
                wants.push(want);
                continue;
            }
            let misses = plan.commits.entry(want.commit).or_default();
            if !misses.switched {
                let in_batch = counted.iter().position(|(commit, _)| *commit == want.commit);
                let over = if in_batch.is_some() {
                    misses.blobs >= self.config.bulk_after_blobs
                } else {
                    misses.batches >= self.config.bulk_after_batches
                        || misses.blobs >= self.config.bulk_after_blobs
                };
                if over {
                    misses.switched = true;
                    self.counters.inc(Counter::FetchBulkSwitches);
                } else {
                    match in_batch {
                        Some(at) => counted[at].1 += 1,
                        None => {
                            misses.batches += 1;
                            counted.push((want.commit, 1));
                        }
                    }
                    misses.blobs += 1;
                    wants.push(want);
                    continue;
                }
            }
            if let Some(slot) = table.slots.get_mut(&want.id) {
                slot.bulk = Some(want);
            }
            if misses.streams == 0 && !misses.queued {
                misses.queued = true;
                plan.bulk_waiting.push_back(want.commit);
            }
        }
        (wants, counted, stored)
    }

    /// Gives back what a miss batch that failed, or was not sent,
    /// counted for the bulk switch: nothing is remembered about a
    /// failure (rule 5). A commit that switched meanwhile stays
    /// switched. One whose stream ended well meanwhile has a fresh
    /// count, which this lowers at most to zero.
    fn uncount(plan: &mut Plan, counted: &[(Oid, u32)]) {
        for (commit, blobs) in counted {
            if let Some(misses) = plan.commits.get_mut(commit)
                && !misses.switched
            {
                misses.batches = misses.batches.saturating_sub(1);
                misses.blobs = misses.blobs.saturating_sub(*blobs);
            }
        }
    }

    /// The neighbour set of a batch (rule 2). Reads the stores and holds
    /// no lock.
    fn neighbours_of(&self, wants: &[Queued]) -> Vec<ContentId> {
        let wanted: Vec<Wanted> = wants
            .iter()
            .map(|want| Wanted {
                id: want.id,
                dir_tree: want.dir_tree,
                parent_tree: want.parent_tree,
            })
            .collect();
        let limits = Limits {
            max_blobs: usize::try_from(self.config.neighbour_max_blobs).unwrap_or(usize::MAX),
            max_bytes: self.config.neighbour_max_bytes,
        };
        let trees = self.stores.trees.snapshot();
        let blobs = self.stores.blobs.snapshot();
        choose(&trees, &wanted, limits, |id| !blobs.contains(id))
    }

    /// Hands a batch to a worker. A neighbour that is wanted or in
    /// flight elsewhere is left out: it is fetched once (rule 3). So
    /// is a want that was answered while the neighbours were chosen:
    /// its blob is gone from the table, or it is there again for a
    /// later want, which has a queue entry of its own.
    fn send_batch(
        &self,
        plan: &mut Plan,
        wants: &[Queued],
        neighbours: Vec<ContentId>,
        counted: &[(Oid, u32)],
    ) {
        let mut ids = Vec::with_capacity(wants.len() + neighbours.len());
        if !self.stopped() {
            let mut table = lock(&self.table);
            ids.extend(
                wants
                    .iter()
                    .map(|want| want.id)
                    .filter(|id| table.slots.get(id).is_some_and(|slot| !slot.queued)),
            );
            if !ids.is_empty() {
                for id in neighbours {
                    if !table.slots.contains_key(&id) && !table.pending.contains_key(&id) {
                        table.slots.insert(id, Slot::default());
                        ids.push(id);
                    }
                }
            }
        }
        let sent = !ids.is_empty()
            && plan
                .jobs
                .as_ref()
                .is_some_and(|jobs| jobs.send(Job::Batch(ids, counted.to_vec())).is_ok());
        if !sent {
            plan.in_flight -= 1;
            Shared::uncount(plan, counted);
        }
    }

    fn run_batch(&self, ids: &[ContentId], counted: &[(Oid, u32)]) {
        let started = Instant::now();
        self.counters.inc(Counter::FetchRequests);
        self.counters.inc(Counter::FetchBlobBatches);
        let mut intake = Intake::new(self);
        intake.expected = Some(ids.iter().copied().collect());
        let result = self.upstream.get_blobs(ids, &mut intake);
        let (tally, error, store_error) = intake.finish_batch(result);
        if error.is_some() {
            Shared::uncount(&mut lock(&self.plan), counted);
        }
        self.counters.add(Counter::FetchBlobWireBytes, tally.wire_bytes);
        self.counters.add(Counter::FetchBlobContentBytes, tally.content_bytes);
        self.emit(
            op::FETCH_BLOBS,
            started,
            None,
            &[
                (Counter::FetchRequests, 1),
                (Counter::FetchBlobBatches, 1),
                (Counter::FetchBlobs, tally.stored),
                (Counter::FetchBlobWireBytes, tally.wire_bytes),
                (Counter::FetchBlobContentBytes, tally.content_bytes),
            ],
            Ended { reason: Some("miss"), error: error.as_ref(), store_error },
        );
        self.maintain_if_due();
    }

    // ----- Segment streams -----

    /// Answers the wants that wait for the segment stream of `commit`
    /// and whose blob is in the store by now.
    fn sweep_bulk(&self, commit: &Oid) {
        let blobs = self.stores.blobs.snapshot();
        let mut table = lock(&self.table);
        let stored: Vec<ContentId> = table
            .slots
            .iter()
            .filter(|(id, slot)| slot.waits_for(commit) && blobs.contains(id))
            .map(|(id, _)| *id)
            .collect();
        let waiters: Vec<Waiter> = stored.iter().flat_map(|id| table.take(id)).collect();
        drop(table);
        for waiter in waiters {
            (waiter.done)(Ok(BlobOutcome::Stored));
        }
    }

    /// Runs the segment transfer of a commit and settles the wants that
    /// waited for it. `counted` says that the planner already counted
    /// the stream for the commit.
    fn transfer_segments(
        &self,
        commit: &Oid,
        deadline: Option<Instant>,
        reason: &str,
        counted: bool,
    ) -> Result<PrefetchReport, FetchError> {
        let started = Instant::now();
        if !counted {
            lock(&self.plan).commits.entry(*commit).or_default().streams += 1;
        }
        let mut store_error = None;
        let result = self.run_segments(commit, deadline, &mut store_error);
        if result.is_err() {
            self.counters.inc(Counter::FetchFailures);
        }
        self.end_segments(commit, &result);
        let report = result.as_ref().copied().unwrap_or_default();
        self.emit(
            op::FETCH_SEGMENTS,
            started,
            Some(commit),
            &[
                (Counter::FetchRequests, report.net_requests),
                (Counter::FetchSegmentCalls, report.net_requests),
                (Counter::FetchSegmentWireBytes, report.wire_bytes),
                (Counter::FetchBlobs, report.blobs_fetched),
            ],
            Ended { reason: Some(reason), error: result.as_ref().err(), store_error },
        );
        self.maintain_if_due();
        result
    }

    /// The segment transfer of a commit. A failure of the node store
    /// is the transfer's error when the stream itself ended well;
    /// beside another error it is left in `store_error`, for the event.
    fn run_segments(
        &self,
        commit: &Oid,
        deadline: Option<Instant>,
        store_error: &mut Option<StoreError>,
    ) -> Result<PrefetchReport, FetchError> {
        let root = self
            .stores
            .roots
            .root_of(commit)
            .ok_or(FetchError::UnknownCommit { commit: *commit })?;
        // What the commit lacks, and which complete roots can stand as
        // have roots: both from the stores as they are now.
        let (absent, have_roots) = {
            let trees = self.stores.trees.snapshot();
            let blobs = self.stores.blobs.snapshot();
            let mut presence = Presence::new(&trees, &blobs);
            let absent = presence.absent_below(&root)?;
            if absent.is_empty() {
                return Ok(PrefetchReport::default());
            }
            // A stream into a full store would be fetched again by every
            // later read: misses are served from batches instead.
            if self.store_full() {
                return Err(FetchError::StoreFull(format!(
                    "the blobs of commit {commit} cannot be stored"
                )));
            }
            let mut have_roots = Vec::new();
            for candidate in self.stores.roots.recent(hr_proto::MAX_HAVE_ROOTS + 1) {
                if have_roots.len() < hr_proto::MAX_HAVE_ROOTS
                    && candidate != root
                    && presence.complete(&candidate)
                {
                    have_roots.push(candidate);
                }
            }
            (absent, have_roots)
        };
        let mode = if have_roots.is_empty() { SegmentMode::Checkpoint } else { SegmentMode::Delta };
        let mut in_use = have_roots.clone();
        in_use.push(root);
        let _in_use = self.use_roots(in_use);
        let request = DeltaRequest { root_tree: root, have_roots, commit: Some(*commit) };

        let mut intake = Intake::new(self);
        intake.absent = Some(absent);
        intake.bulk_commit = Some(*commit);
        intake.deadline = deadline;
        let mut cursor = SegmentCursor::default();
        let mut calls = 0u64;
        let outcome = loop {
            if self.stopped() {
                break Err(FetchError::Abandoned);
            }
            calls += 1;
            self.counters.inc(Counter::FetchRequests);
            self.counters.inc(Counter::FetchSegmentCalls);
            let before = intake.tally.wire_bytes;
            let result = self.upstream.get_segments(&request, mode, &mut cursor, &mut intake);
            self.counters.add(Counter::FetchSegmentWireBytes, intake.tally.wire_bytes - before);
            let in_time = deadline.is_none_or(|deadline| Instant::now() < deadline);
            match result {
                Ok(done) if intake.splitter.held() > 0 || done.bytes != cursor.offset => {
                    self.counters.inc(Counter::FetchVerifyFailures);
                    break Err(FetchError::Corrupt(format!(
                        "the segment stream ended at byte {} of {}, {} bytes into a frame",
                        cursor.offset,
                        done.bytes,
                        intake.splitter.held()
                    )));
                }
                Ok(done) if done.frames != intake.stream_frames => {
                    self.counters.inc(Counter::FetchVerifyFailures);
                    break Err(FetchError::Corrupt(format!(
                        "the segment stream carried {} frames and states {}",
                        intake.stream_frames, done.frames
                    )));
                }
                Ok(_) => break Ok(()),
                // The server rewrote its segments: what was verified
                // stands, the stream starts again from its first byte.
                // Its frames come a second time and are verified a
                // second time (`Intake::verify`).
                Err(UpstreamError::StreamChanged) if calls < SEGMENT_CALLS && in_time => {
                    cursor = SegmentCursor::default();
                    intake.splitter.reset();
                    intake.stream_frames = 0;
                }
                // The stream broke: resume where it stopped.
                Err(UpstreamError::Unavailable(_) | UpstreamError::Timeout(_))
                    if calls < SEGMENT_CALLS && in_time => {}
                Err(error) if intake.out_of_time(&error) => {
                    break Err(FetchError::Timeout {
                        what: format!("the blobs of commit {commit}"),
                    });
                }
                Err(error) => break Err(failure_of(&error)),
            }
        };
        intake.commit();
        let report = PrefetchReport {
            net_requests: calls,
            blobs_fetched: intake.tally.stored,
            wire_bytes: intake.tally.wire_bytes,
        };
        self.counters.add(Counter::FetchBlobContentBytes, intake.tally.content_bytes);
        if let Err(error) = outcome {
            *store_error = intake.store_error.take();
            return Err(error);
        }
        // The stream ended well. It made the commit present only if the
        // store took every frame and the server sent every blob. The
        // store took every frame when it never failed and no frame was
        // verified in memory only: a store that was at its cap for a
        // part of the stream took nothing in that part, also when it
        // has room again by now. Where the store stands after the
        // stream says nothing: frames that are in it are in it, also
        // when they filled it.
        if let Some(error) = intake.store_error.take() {
            return Err(store_failure(error));
        }
        if intake.unstored > 0 {
            return Err(FetchError::StoreFull(format!(
                "the blobs of commit {commit} cannot all be stored"
            )));
        }
        let left = intake.absent.as_ref().map_or(0, HashSet::len);
        if left > 0 {
            return Err(FetchError::NotOnServer {
                what: format!("{left} blobs of commit {commit}"),
            });
        }
        Ok(report)
    }

    /// Settles the wants that waited for the segment stream of `commit`
    /// when the last stream of the commit has ended. They are answered:
    /// with the blob when the store holds it, with the stream's failure
    /// otherwise. Two failures are not the wants' own, and a want is
    /// then given back to the planner instead:
    ///
    /// - The stream's own deadline passed. Only a prefetch has one, and
    ///   it is its caller's: a READ ends at its own (rule 5). The
    ///   commit stays switched, so the planner starts a stream for the
    ///   wants, which has no deadline but theirs.
    /// - The node's store could not keep the stream: it is at its cap
    ///   or it failed. What such a stream brought would be fetched
    ///   again by every later read, so the commit's count starts
    ///   afresh and the wants go into miss batches, which serve from
    ///   memory (rule 7). They go there whatever the fresh count says
    ///   (`Queued::batch_only`), so that no want is handed from stream
    ///   to stream.
    fn end_segments(&self, commit: &Oid, result: &Result<PrefetchReport, FetchError>) {
        let mut plan = lock(&self.plan);
        let last = match result {
            Ok(_) => true,
            Err(_) => plan.commits.get_mut(commit).is_none_or(|misses| {
                misses.streams = misses.streams.saturating_sub(1);
                misses.streams == 0
            }),
        };
        let outlived = matches!(result, Err(FetchError::Timeout { .. }));
        let unkept = matches!(result, Err(FetchError::StoreFull(_) | FetchError::Store(_)));
        let switched = plan.commits.get(commit).is_some_and(|misses| misses.switched);
        if last && (result.is_ok() || (unkept && switched)) {
            // The commit is whole, or a stream is of no use to it now:
            // its count starts afresh.
            plan.commits.remove(commit);
        }
        let mut ended: Vec<(ContentId, Vec<Waiter>, bool)> = Vec::new();
        if last {
            let blobs = self.stores.blobs.snapshot();
            let mut table = lock(&self.table);
            let waiting: Vec<ContentId> = table
                .slots
                .iter()
                .filter(|(_, slot)| slot.waits_for(commit))
                .map(|(id, _)| *id)
                .collect();
            for id in waiting {
                if blobs.contains(&id) {
                    ended.push((id, table.take(&id), true));
                } else if outlived || unkept {
                    if let Some(slot) = table.slots.get_mut(&id)
                        && let Some(want) = slot.bulk.take()
                    {
                        slot.queued = true;
                        plan.queue.push_back(Queued { batch_only: unkept, ..want });
                    }
                } else {
                    ended.push((id, table.take(&id), false));
                }
            }
        }
        drop(plan);
        for (id, waiters, stored) in ended {
            for waiter in waiters {
                let answer = match (stored, result) {
                    (true, _) => Ok(BlobOutcome::Stored),
                    (false, Ok(_)) => Err(FetchError::NotOnServer { what: blob_name(&id) }),
                    (false, Err(error)) => Err(restate(error)),
                };
                (waiter.done)(answer);
            }
        }
        self.wake.notify_all();
    }
}

/// The failure of a transfer or of a blob, restated for one more
/// waiter: errors do not clone, and each waiter gets its own. This is
/// the one way an error reaches several waiters.
fn restate(error: &FetchError) -> FetchError {
    match error {
        FetchError::Timeout { what } => FetchError::Timeout { what: what.clone() },
        FetchError::NotOnServer { what } => FetchError::NotOnServer { what: what.clone() },
        FetchError::Refused { commit, reason } => {
            FetchError::Refused { commit: *commit, reason: reason.clone() }
        }
        FetchError::Upstream(error) => FetchError::Upstream(error.clone()),
        FetchError::UnknownCommit { commit } => FetchError::UnknownCommit { commit: *commit },
        FetchError::StoreFull(what) => FetchError::StoreFull(what.clone()),
        FetchError::Cancelled => FetchError::Cancelled,
        FetchError::Abandoned => FetchError::Abandoned,
        FetchError::Corrupt(reason) => FetchError::Corrupt(reason.clone()),
        FetchError::Restated { kind, code, message } => {
            FetchError::Restated { kind: *kind, code, message: message.clone() }
        }
        // Store and file errors carry a system error that does not
        // clone. A waiter is told what failed under the same class and
        // code: a store that failed is not corrupt received data.
        other @ (FetchError::Store(_) | FetchError::Roots(_)) => FetchError::Restated {
            kind: other.kind(),
            code: other.code(),
            message: other.to_string(),
        },
    }
}

/// How a transfer ended, as its event tells it.
struct Ended<'a> {
    /// Why the transfer was made: the event's field `reason`.
    reason: Option<&'a str>,
    /// The transfer's failure.
    error: Option<&'a FetchError>,
    /// A failure of the node store during the transfer: the event's
    /// field `store_error`.
    store_error: Option<StoreError>,
}

/// What one closure fetch did, for its event and its result.
#[derive(Default)]
struct ClosureFetch {
    /// Network requests made.
    requests: u64,
    /// Tree records stored.
    trees: u64,
    /// Bytes of the tree stream received.
    wire: u64,
    /// The store's failure to take the aux blobs, when it had one.
    aux_store_error: Option<StoreError>,
}

/// The fetcher. Cheap to share: every method takes `&self`.
pub struct Fetcher {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fetcher").field("config", &self.shared.config).finish_non_exhaustive()
    }
}

impl Fetcher {
    /// A fetcher over an upstream and the node store. Starts no thread
    /// until the first miss.
    pub fn new(
        upstream: Arc<dyn Upstream>,
        stores: FetchStores,
        config: FetchConfig,
        counters: Arc<Counters>,
        events: Arc<dyn EventSink>,
    ) -> Fetcher {
        Fetcher {
            shared: Arc::new(Shared {
                upstream,
                stores,
                config,
                counters,
                events,
                plan: Mutex::default(),
                wake: Condvar::new(),
                table: Mutex::default(),
                transfers: Mutex::default(),
                ensured: Condvar::new(),
                stopped: AtomicBool::new(false),
                store_limit: AtomicU64::new(u64::MAX),
                maintaining: AtomicBool::new(false),
            }),
        }
    }

    /// Set the byte cap of the tree and blob stores (rule 7), or lift it
    /// with `None`. At the cap a missed blob is served and not stored,
    /// and a closure delta is refused with [`FetchError::StoreFull`].
    /// The cap is the store's share of `store.max_bytes`; the owner of
    /// the node's disk budget sets it. Without a call there is no cap.
    pub fn set_store_limit(&self, max_bytes: Option<u64>) {
        self.shared.store_limit.store(max_bytes.unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// Make the tree closure of a commit complete on the node (rule 1).
    /// Returns at once, with no request, when it already is.
    ///
    /// When another thread is fetching the same commit, this call waits
    /// for it, up to `deadline`, and makes no request of its own unless
    /// that fetch failed.
    pub fn ensure_snapshot(
        &self,
        commit: &Oid,
        root_tree: Option<&Oid>,
        deadline: Instant,
    ) -> Result<SnapshotReady, FetchError> {
        let shared = &*self.shared;
        let waited_for =
            || FetchError::Timeout { what: format!("the tree closure of commit {commit}") };
        let _ensuring = loop {
            if let Some(held) = shared.stores.roots.root_of(commit) {
                return match root_tree {
                    Some(given) if *given != held => Err(FetchError::Corrupt(format!(
                        "commit {commit} is complete with root tree {held}, not {given}"
                    ))),
                    _ => Ok(SnapshotReady { root_tree: held, net_requests: 0, trees_fetched: 0 }),
                };
            }
            if shared.stopped() {
                return Err(FetchError::Abandoned);
            }
            let mut transfers = lock(&shared.transfers);
            if transfers.ensuring.insert(*commit) {
                break Ensuring { shared, commit: *commit };
            }
            let left = deadline.checked_duration_since(Instant::now()).ok_or_else(waited_for)?;
            // Woken or timed out: look at the roots again.
            let _ = shared.ensured.wait_timeout(transfers, left);
        };
        let started = Instant::now();
        let mut did = ClosureFetch::default();
        let result = self.fetch_closure(commit, root_tree, deadline, &mut did);
        if result.is_err() {
            shared.counters.inc(Counter::FetchFailures);
        }
        shared.emit(
            op::FETCH_TREES,
            started,
            Some(commit),
            &[
                (Counter::FetchRequests, did.requests),
                (Counter::FetchTrees, did.trees),
                (Counter::FetchTreeWireBytes, did.wire),
            ],
            Ended {
                reason: None,
                error: result.as_ref().err(),
                store_error: did.aux_store_error.take(),
            },
        );
        result.map(|root_tree| SnapshotReady {
            root_tree,
            net_requests: did.requests,
            trees_fetched: did.trees,
        })
    }

    /// The requests of [`Fetcher::ensure_snapshot`]: a resolve when the
    /// root is not given, then one closure delta.
    fn fetch_closure(
        &self,
        commit: &Oid,
        root_tree: Option<&Oid>,
        deadline: Instant,
        did: &mut ClosureFetch,
    ) -> Result<Oid, FetchError> {
        let shared = &*self.shared;
        let timeout =
            || FetchError::Timeout { what: format!("the tree closure of commit {commit}") };
        if shared.store_full() {
            return Err(FetchError::StoreFull(format!(
                "the trees of commit {commit} cannot be stored"
            )));
        }
        let root = match root_tree {
            Some(root) => *root,
            None => {
                if Instant::now() >= deadline {
                    return Err(timeout());
                }
                did.requests += 1;
                shared.counters.inc(Counter::FetchRequests);
                shared.counters.inc(Counter::FetchResolveCalls);
                let query = RefQuery { refs: Vec::new(), commits: vec![*commit], ingest: true };
                let resolution = shared.upstream.resolve(&query)?;
                let item = resolution.items.first().ok_or_else(|| {
                    FetchError::Upstream(UpstreamError::Malformed(
                        "a resolve of one commit returned no item".to_owned(),
                    ))
                })?;
                // An item about another commit is no answer about this
                // one: its root tree would be marked as this commit's.
                if item.commit != Some(*commit) {
                    return Err(FetchError::Upstream(UpstreamError::Malformed(format!(
                        "a resolve of commit {commit} returned an item of {}",
                        item.commit
                            .map_or_else(|| "no commit".to_owned(), |named| named.to_string())
                    ))));
                }
                match item.state {
                    IngestState::Ingested => item.root_tree.ok_or_else(|| {
                        FetchError::Upstream(UpstreamError::Malformed(format!(
                            "commit {commit} is ingested and has no root tree"
                        )))
                    })?,
                    IngestState::Pending => {
                        return Err(FetchError::Timeout {
                            what: format!("the ingest of commit {commit}"),
                        });
                    }
                    IngestState::Unknown => {
                        return Err(FetchError::NotOnServer { what: format!("commit {commit}") });
                    }
                    IngestState::Refused => {
                        return Err(FetchError::Refused {
                            commit: *commit,
                            reason: item.refusal.clone(),
                        });
                    }
                }
            }
        };
        if Instant::now() >= deadline {
            return Err(timeout());
        }
        let have_roots = shared.stores.roots.recent(hr_proto::MAX_HAVE_ROOTS);
        let mut in_use = have_roots.clone();
        in_use.push(root);
        let _in_use = shared.use_roots(in_use);
        let request = DeltaRequest { root_tree: root, have_roots, commit: Some(*commit) };
        let mut aux = Intake::new(shared);
        aux.deadline = Some(deadline);
        let mut intake = TreeIntake {
            batch: shared.stores.trees.batch().map_err(store_failure)?,
            aux,
            received: HashSet::new(),
            named: HashSet::new(),
            records: 0,
            wire_bytes: 0,
            store_error: None,
        };
        did.requests += 1;
        shared.counters.inc(Counter::FetchRequests);
        shared.counters.inc(Counter::FetchTreeCalls);
        let result = shared.upstream.get_trees(&request, &mut intake);
        did.wire = intake.wire_bytes;
        shared.counters.add(Counter::FetchTreeWireBytes, intake.wire_bytes);
        let done = match result {
            Ok(done) => done,
            Err(error) => {
                // Nothing of a stream that did not end well is kept:
                // the tree batch, the aux batch and the aux frames kept
                // for wants are dropped with the intake.
                return Err(match (intake.store_error.take(), intake.aux.out_of_time(&error)) {
                    (Some(error), _) => store_failure(error),
                    (None, true) => timeout(),
                    (None, false) => failure_of(&error),
                });
            }
        };
        let corrupt = |reason: String| {
            shared.counters.inc(Counter::FetchVerifyFailures);
            FetchError::Corrupt(reason)
        };
        if done.records != intake.records {
            return Err(corrupt(format!(
                "the tree stream of {root} carried {} records and states {}",
                intake.records, done.records
            )));
        }
        if intake.aux.splitter.held() > 0 {
            return Err(corrupt(format!("the tree stream of {root} ended inside a frame")));
        }
        if done.aux_blobs != intake.aux.stream_frames {
            return Err(corrupt(format!(
                "the tree stream of {root} carried {} aux frames and states {}",
                intake.aux.stream_frames, done.aux_blobs
            )));
        }
        // The closure check: whatever the new records name must be new
        // too, or held already.
        let held = shared.stores.trees.snapshot();
        let lacking = std::iter::once(&root)
            .chain(&intake.named)
            .find(|tree| !intake.received.contains(tree) && !held.contains(tree));
        if let Some(tree) = lacking {
            return Err(corrupt(format!("the closure of {root} lacks tree {tree}")));
        }
        drop(held);
        let TreeIntake { batch, mut aux, .. } = intake;
        let report = batch.commit().map_err(store_failure)?;
        did.trees = report.records;
        shared.counters.add(Counter::FetchTrees, report.records);
        // The ignore and attribute blobs are a head start for the first
        // status, not part of the closure: a store that cannot take them
        // costs their first reads a fetch. It is counted and named in
        // the event all the same.
        shared.counters.add(Counter::FetchBlobWireBytes, aux.tally.wire_bytes);
        shared.counters.add(Counter::FetchBlobContentBytes, aux.tally.content_bytes);
        aux.commit();
        did.aux_store_error = aux.store_error.take();
        shared.stores.roots.mark_complete(commit, &root)?;
        Ok(root)
    }

    /// Queue one want and return (rules 2 to 8). `done` is called exactly
    /// once, on a fetcher thread or on the thread that calls
    /// [`Fetcher::cancel`] or [`Fetcher::shutdown`]: when the blob is
    /// readable, when the fetch failed, at the deadline, on a cancel of
    /// `key`, or at shutdown. It is called on the calling thread, before
    /// this returns, when the blob is readable already or the fetcher
    /// was shut down. snapfs calls this from a request thread whose READ
    /// found the blob absent, so that the READ holds no thread; `key` is
    /// the READ's request key. A test that wants to block wraps the
    /// callback in a channel.
    pub fn request_blob(&self, want: &BlobWant, deadline: Instant, key: u64, done: BlobCallback) {
        let shared = &self.shared;
        let mut plan = lock(&shared.plan);
        if shared.stopped() {
            drop(plan);
            done(Err(FetchError::Abandoned));
            return;
        }
        let mut table = lock(&shared.table);
        // Verified and not committed yet, wanted already, or stored
        // since the caller looked: in each case there is nothing to
        // queue. A blob that a miss batch is fetching is in one of the
        // three at every moment, so no second batch asks for it (rule
        // 3). A segment stream that has the blob on its way is not
        // looked at: the READ does not wait for it.
        if let Some(frame) = table.pending.get(&want.id).map(Arc::clone) {
            drop(table);
            drop(plan);
            done(Ok(BlobOutcome::Unstored(frame)));
            return;
        }
        let waiter = Waiter { key, deadline, done };
        if table.slots.contains_key(&want.id) {
            table.add_waiter(want.id, waiter);
            drop(table);
            drop(plan);
            // The planner may have to wake earlier for this deadline.
            shared.wake.notify_all();
            return;
        }
        if shared.stores.blobs.contains(&want.id) {
            drop(table);
            drop(plan);
            (waiter.done)(Ok(BlobOutcome::Stored));
            return;
        }
        if let Err(error) = shared.start_threads(&mut plan) {
            drop(table);
            drop(plan);
            (waiter.done)(Err(FetchError::Upstream(UpstreamError::Unavailable(format!(
                "the fetch threads did not start: {error}"
            )))));
            return;
        }
        table.slots.insert(want.id, Slot { queued: true, ..Slot::default() });
        table.add_waiter(want.id, waiter);
        drop(table);
        plan.queue.push_back(Queued {
            id: want.id,
            commit: want.commit,
            dir_tree: want.dir_tree,
            parent_tree: want.parent_tree,
            batch_only: false,
        });
        drop(plan);
        shared.wake.notify_all();
    }

    /// End the want queued with `key` now, with
    /// [`FetchError::Cancelled`]. An unknown key is ignored: the want may
    /// have ended a moment ago. The blob is still fetched and stored if
    /// another want or the batch needs it.
    pub fn cancel(&self, key: u64) {
        let taken = lock(&self.shared.table).take_key(key);
        for waiter in taken.map(|(_, waiters)| waiters).unwrap_or_default() {
            (waiter.done)(Err(FetchError::Cancelled));
        }
    }

    /// Make every blob of a commit present, by segment streams. Live
    /// misses keep their priority: prefetch runs on the calling thread
    /// and takes none of the transfers that miss batches use. The number
    /// of requests does not grow with the tree (B-COLD-FETCH-REQUESTS).
    ///
    /// A commit whose trees are not on the node yet is ensured first
    /// ([`Fetcher::ensure_snapshot`]); its requests are in the report.
    pub fn prefetch_blobs(
        &self,
        commit: &Oid,
        deadline: Instant,
    ) -> Result<PrefetchReport, FetchError> {
        if self.shared.stopped() {
            return Err(FetchError::Abandoned);
        }
        let mut requests = 0;
        if self.shared.stores.roots.root_of(commit).is_none() {
            requests = self.ensure_snapshot(commit, None, deadline)?.net_requests;
        }
        let report = self.shared.transfer_segments(commit, Some(deadline), "prefetch", false)?;
        Ok(PrefetchReport { net_requests: requests + report.net_requests, ..report })
    }

    /// Merge the young, small files of the tree and blob stores, at a
    /// cost that follows what was added since the last call. The fetcher
    /// is the stores' only writer, so their upkeep is its to run: it
    /// does so by itself after miss batches and segment transfers, once
    /// [`MAINTAIN_AFTER_SEGMENTS`] segments wait for an index. A caller
    /// with idle time (the daemon, after it answered an `EnsureSnapshot`)
    /// calls this to merge tree runs sooner: a closure delta leaves one
    /// run, and this is not done inside `ensure_snapshot`, where a
    /// create waits. Returns what was done; nothing when another thread
    /// was already at it.
    pub fn maintain(&self) -> Result<Maintenance, FetchError> {
        match self.shared.maintain() {
            Some(result) => result.map_err(store_failure),
            None => Ok(Maintenance::default()),
        }
    }

    /// The root trees that running closure deltas and segment streams
    /// depend on: the roots they fetch and the have roots they named.
    /// Collection treats them as live and reads this again before each
    /// drop (`hr_api::snapfs`, "Pins").
    pub fn roots_in_use(&self) -> Vec<Oid> {
        let mut roots: Vec<Oid> = lock(&self.shared.transfers)
            .running
            .iter()
            .flat_map(|(_, roots)| roots.iter().copied())
            .collect();
        roots.sort_unstable();
        roots.dedup();
        roots
    }

    /// Transfers running on the fetcher's workers right now: miss
    /// batches and the segment streams of commits that switched, each
    /// until its store commit and the upkeep after it have ended. A
    /// gauge: for stats, and for an owner that must not take the store
    /// away under a transfer. After [`Fetcher::shutdown`] it only falls.
    pub fn transfers_in_flight(&self) -> usize {
        lock(&self.shared.plan).in_flight
    }

    /// Stop the planner and the workers for a drain. Every want that is
    /// waiting ends with [`FetchError::Abandoned`], and so does every
    /// want queued afterwards. Transfers in flight are not waited for:
    /// one that still ends is verified and stored (rule 8), the others
    /// end with the process.
    pub fn shutdown(&self) {
        let shared = &self.shared;
        let (waiters, planner) = {
            let mut plan = lock(&shared.plan);
            shared.stopped.store(true, Ordering::Release);
            plan.queue.clear();
            plan.bulk_waiting.clear();
            // The workers end when the channel has no sender left.
            plan.jobs = None;
            let mut table = lock(&shared.table);
            let waiters: Vec<Waiter> =
                table.slots.drain().flat_map(|(_, slot)| slot.waiters).collect();
            table.by_key.clear();
            table.deadlines.clear();
            (waiters, plan.planner.take())
        };
        shared.wake.notify_all();
        shared.ensured.notify_all();
        for waiter in waiters {
            (waiter.done)(Err(FetchError::Abandoned));
        }
        if let Some(planner) = planner
            && planner.thread().id() != std::thread::current().id()
        {
            let _ = planner.join();
        }
    }
}

impl Drop for Fetcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A waiter of a transfer that failed in the node's store is told
    /// so under the store's class and code. Such a failure is not
    /// corrupt received data, and saying so would send whoever reads
    /// the error to the server.
    #[test]
    fn a_failure_of_the_node_is_restated_under_its_own_class_and_code() {
        let io = || std::io::Error::other("the disk said no");
        let node_failures = [
            FetchError::Store(StoreError::Missing { id: ObjectId::Tree(Oid::ZERO) }),
            FetchError::Store(StoreError::Io {
                op: "write",
                path: PathBuf::from("store/blobs/tmp"),
                source: io(),
            }),
            FetchError::Roots(DurableError::Io {
                op: "append to",
                path: PathBuf::from("store/roots"),
                source: io(),
            }),
        ];
        for error in &node_failures {
            let once = restate(error);
            let twice = restate(&once);
            for told in [&once, &twice] {
                assert!(matches!(told, FetchError::Restated { .. }), "{told:?}");
                assert_eq!(
                    (told.kind(), told.code(), told.to_string()),
                    (error.kind(), error.code(), error.to_string())
                );
                assert_ne!(told.kind(), ErrorKind::Corrupt, "{told:?}");
            }
        }
        // Every other error is restated as itself.
        let timeout = FetchError::Timeout { what: "the blobs".to_owned() };
        assert!(matches!(restate(&timeout), FetchError::Timeout { what } if what == "the blobs"));
        let corrupt = restate(&FetchError::Corrupt("a frame".to_owned()));
        assert_eq!((corrupt.kind(), corrupt.code()), (ErrorKind::Corrupt, "fetch.corrupt"));
    }

    /// A want can be answered between the moment the planner takes it
    /// off the queue and the moment it hands the batch to a worker:
    /// the neighbours are chosen in between, with no lock held. When
    /// the blob is wanted again by then, the later want has a queue
    /// entry of its own, and the batch that was being formed does not
    /// ask for the blob as well (rule 3).
    #[test]
    fn a_want_answered_while_its_batch_was_formed_is_sent_once_for_the_later_want() {
        use hr_api::event::MemorySink;
        use hr_testkit::TempDir;

        use crate::fake::FakeUpstream;

        let dir = TempDir::new("hr-fetch-fetcher-formed").unwrap();
        let stores = FetchStores {
            trees: Arc::new(TreeStore::open(&dir.path().join("trees")).unwrap()),
            blobs: Arc::new(BlobStore::open(&dir.path().join("blobs")).unwrap()),
            roots: Arc::new(Roots::open(&dir.path().join("roots")).unwrap()),
        };
        let upstream = Arc::new(FakeUpstream::new(stores.trees.clone(), stores.blobs.clone()));
        let fetcher = Fetcher::new(
            upstream,
            stores,
            FetchConfig::default(),
            Arc::new(Counters::new()),
            Arc::new(MemorySink::default()),
        );
        let shared = &*fetcher.shared;
        let id = ContentId::Blob(Oid::from_bytes([7; 20]));
        let entry = Queued {
            id,
            commit: Oid::from_bytes([1; 20]),
            dir_tree: Oid::from_bytes([2; 20]),
            parent_tree: None,
            batch_only: false,
        };
        let (answers, answered) = channel::<bool>();
        // What `request_blob` does for a want, without the threads: the
        // planner's steps are made by hand below, in the order of the
        // race.
        let queue = |plan: &mut Plan, key: u64| {
            let mut table = lock(&shared.table);
            table.slots.insert(id, Slot { queued: true, ..Slot::default() });
            let answers = answers.clone();
            let done: BlobCallback = Box::new(move |answer| {
                let _ = answers.send(answer.is_ok());
            });
            table.add_waiter(id, Waiter { key, deadline: Instant::now(), done });
            plan.queue.push_back(entry);
        };
        let (jobs, work) = channel::<Job>();
        let mut plan = lock(&shared.plan);
        plan.jobs = Some(jobs);
        queue(&mut plan, 1);
        let (wants, counted, stored) = shared.take_wants(&mut plan);
        assert_eq!((wants.len(), stored.len()), (1, 0));
        plan.in_flight += 1;
        // While the neighbours are chosen: another transfer answers the
        // want, and the blob is wanted again.
        let taken = lock(&shared.table).take(&id);
        for waiter in taken {
            (waiter.done)(Err(FetchError::Cancelled));
        }
        assert_eq!(answered.try_recv(), Ok(false));
        queue(&mut plan, 2);
        shared.send_batch(&mut plan, &wants, Vec::new(), &counted);
        // The batch that was being formed had nothing left to ask for.
        assert!(work.try_recv().is_err());
        assert_eq!(plan.in_flight, 0);
        // The later want's entry takes the blob: one batch, one id.
        let (wants, counted, stored) = shared.take_wants(&mut plan);
        assert!(stored.is_empty());
        plan.in_flight += 1;
        shared.send_batch(&mut plan, &wants, Vec::new(), &counted);
        assert!(matches!(work.try_recv(), Ok(Job::Batch(ids, _)) if ids == [id]));
        assert!(work.try_recv().is_err());
        assert!(plan.queue.is_empty());
        // Nothing runs the batch here: the transfer is taken back, so
        // that the fetcher is dropped with nothing in flight.
        plan.in_flight = 0;
        plan.jobs = None;
        drop(plan);
        drop(fetcher);
        assert_eq!(answered.try_recv(), Ok(false));
    }

    /// A disk that is full is named a full store, whatever the store
    /// was doing; any other failure of the store stays what it is.
    #[test]
    fn a_full_disk_is_named_a_full_store() {
        let failed = |kind: std::io::ErrorKind| StoreError::Io {
            op: "write",
            path: PathBuf::from("store/blobs/tmp"),
            source: std::io::Error::from(kind),
        };
        let full = store_failure(failed(std::io::ErrorKind::StorageFull));
        assert!(matches!(&full, FetchError::StoreFull(text) if text.contains("store/blobs/tmp")));
        assert_eq!((full.kind(), full.code()), (ErrorKind::Refused, "fetch.store_full"));
        let denied = store_failure(failed(std::io::ErrorKind::PermissionDenied));
        assert!(matches!(denied, FetchError::Store(_)), "{denied:?}");
        assert_eq!((denied.kind(), denied.code()), (ErrorKind::Internal, "fetch.store"));
    }
}
