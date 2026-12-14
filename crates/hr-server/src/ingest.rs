//! Ingest: commits into the server store.
//!
//! For each new commit on a watched ref the server makes the commit
//! complete in its store with `hr_ingest::Ingester` (which finds new
//! objects by asking the store, resolves LFS pointers under the store's
//! policy and writes blobs before tree records), checks attributes and
//! publishes a ref event (architecture, section 9.1). Any other commit
//! the mirror holds is ingested on first request. Reading its objects
//! costs by the objects the store lacks (R-PERF-O-DIFF-NOT-O-TREE); the
//! attribute check costs by the paths it has to ask git about, and
//! paths are not objects: see "What one ingest may cost" below. Whether
//! a ref still reaches the commit is not asked: stock git hands a
//! commit out of the mirror by its id either way ([`crate::mirror`]),
//! and the server answers as git does.
//!
//! One ingest worker owns the store writer (`hr_ingest::IngestStore`:
//! hr-store has one writer). It takes work from **two queues, watched
//! refs first**: a commit that a node asked for by id can be far from
//! anything ingested and take long, and it must not delay `main`
//! (B-INGEST). A commit asked for twice is ingested once and both askers
//! wait for the same result. The worker is a plain thread: `hr-ingest`
//! is synchronous and CPU-bound.
//!
//! A watched commit therefore waits for at most the one ingest that is
//! running when it arrives, never for a queue of on-demand commits. An
//! ingest is not interrupted: `hr-ingest` makes a commit complete in one
//! call. The attribute check that follows it is bounded.
//!
//! ## What one ingest may cost
//!
//! Git stores a subtree once however many paths lead to it, so a commit
//! of a few dozen objects can have more paths than can ever be listed.
//! Attributes belong to paths. The check therefore has two bounds, and
//! a commit that goes over either is refused for lazy mounting, with the
//! reason stored like any other refusal (R-ENG-FAIL-CLOSED: a commit
//! whose attributes were not judged is never called mountable):
//!
//! - the walk that collects the paths reads at most
//!   [`ATTRIBUTE_WALK_ENTRIES`] tree entries. A directory that was
//!   walked and has no path to ask about is remembered and not walked
//!   again at another place, so directories without regular files cost
//!   by tree;
//! - `git check-attr` is given [`ATTRIBUTE_CHECK_LIMIT`] to answer.
//!
//! Both numbers are agent defaults (Proposed). The first is several
//! times the tree entries of the monorepo; no measurement chose the
//! second. The reading of a commit's objects by `hr-ingest` has no
//! bound in this crate.
//!
//! ## The attribute check
//!
//! A commit is refused for lazy mounting when stock `git check-attr`
//! finds a path whose attributes ask for a working-tree conversion other
//! than LFS (section 7.6). The refusal is stored with the commit's state
//! and returned by `ResolveRef`. `hr-ingest` does not make this check;
//! it is this module's. The reason names the first refused path, cut to
//! [`REASON_PATH_BYTES`]: a path can be longer than a record of the
//! commit table.
//!
//! A mount serves a file as its blob, or as the LFS object its pointer
//! names. A stock checkout writes other bytes than the blob's when the
//! path has one of these, and each refuses the commit:
//!
//! - `eol=crlf`: line endings are converted on checkout;
//! - `ident`: `$Id$` is expanded;
//! - `working-tree-encoding` with an encoding other than UTF-8: the
//!   content is re-encoded;
//! - `filter` that names a driver other than `lfs`.
//!
//! `text`, `text=auto` and `eol=lf` do not change what a checkout writes
//! under the line-ending settings every hyperrepo worktree has
//! (`core.autocrlf` and `core.eol` at their defaults on Linux), so they
//! do not refuse. Which attributes a path has is always git's answer;
//! this module only reads the four values.
//!
//! Git is asked about as few paths as the answer needs
//! (R-PERF-O-DIFF-NOT-O-TREE). The attributes of a path follow from the
//! path and the `.gitattributes` files above it. So against a commit
//! that was accepted, the first parent where it was, a commit whose
//! `.gitattributes` files along every changed directory are the same
//! needs only its added paths checked, and a commit that adds no path
//! needs no git process at all. Any other commit is checked in full.
//!
//! ## The commit table: `<state>/commits`
//!
//! The verdict of every ingested commit, so that a restart does not
//! judge again. The `hr_common::durable` header (magic `HRCOMMT\0`,
//! version 1), then checksummed records (the framing of the ref log),
//! appended and not synced: the table is derived, and a lost record
//! costs one ingest that finds nothing new and one attribute check. The
//! ref log is synced, so after a power loss it can name a commit whose
//! record is gone; upkeep ingests it again before anything else when a
//! watched ref is at it, and a node's request does otherwise
//! (`crate::upkeep`).
//!
//! ```text
//! 0   commit      20 bytes
//! 20  root_tree   20 bytes
//! 40  refused     u8      0 accepted, 1 refused
//! 41  reason      the rest, UTF-8, empty when accepted
//! ```
//!
//! A store that reports damage at open (`IngestStore::needs_repair`)
//! voids the table: every commit is ingested again, in full, before it
//! is called ingested.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hr_api::control::Step;
use hr_api::event::{Event, EventSink, op};
use hr_common::durable::{DurableError, FileKind};
use hr_common::error::{Classify, ErrorKind};
use hr_common::{Counter, Counters};
use hr_core::{EntryKind, Oid};
use hr_ingest::{
    CommitInfo, IngestError, IngestOptions, IngestStats, IngestStore, Ingester, LfsPolicy,
    SourceRepo,
};
use hr_store::{TreeSnapshot, TreeView};

use crate::log::RecordLog;
use crate::mirror::Mirror;
use crate::{PROCESS, ServerError, nanos, unix_now};

/// The file kind of the commit table.
pub const COMMIT_TABLE_FILE: FileKind =
    FileKind { magic: *b"HRCOMMT\0", name: "commit table", version: 1 };

/// Ingests between two maintenance passes of the store when the queues
/// never run empty.
const MAINTAIN_EVERY: u32 = 64;

/// How long the queues stay empty before an idle worker maintains the
/// store. Commits that arrive one after the other (a sync of several
/// refs, a node resolving a list) are one burst, not many idle moments.
const MAINTAIN_IDLE: Duration = Duration::from_millis(200);

/// The attributes git is asked about, in the order of its answer.
const ATTRIBUTES: [&str; 4] = ["eol", "ident", "working-tree-encoding", "filter"];

/// The name of the file git reads a directory's attributes from.
const ATTRIBUTES_FILE: &[u8] = b".gitattributes";

/// Bytes of the first refused path that a refusal quotes. Git bounds no
/// path; a record of the commit table holds 64 KiB.
const REASON_PATH_BYTES: usize = 1024;

/// Tree entries the attribute check of one commit may read while it
/// collects the paths to ask git about. A commit that needs more is
/// refused. Proposed, an agent default: the monorepo has about 160,000
/// tree entries, and the first commit of a store reads each once.
pub const ATTRIBUTE_WALK_ENTRIES: usize = 1 << 20;

/// How long `git check-attr` may take to answer for one commit. A
/// commit it does not answer for in that time is refused. Proposed, an
/// agent default: no measurement chose it. What is on record: for the
/// 100,000 paths of one monorepo commit git answered in 0.6 s and in
/// 2.0 s in the test VM (`docs/design/reports/impl-p1-server.md`); for
/// made-up trees of 65,536 and of 262,144 paths it took 33.8 s and
/// 58.1 s on a shared Linux machine (the round 3 evidence verdict of
/// this crate quotes both). So the limit is far from the monorepo and
/// near what a made-up commit costs: on a loaded machine such a commit
/// is refused for the time, and the refusal is stored.
pub const ATTRIBUTE_CHECK_LIMIT: Duration = Duration::from_secs(60);

/// The bounds of one attribute check: see the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckLimits {
    /// Tree entries the path walk may read.
    pub entries: usize,
    /// How long `git check-attr` may take.
    pub time: Duration,
}

impl Default for CheckLimits {
    fn default() -> CheckLimits {
        CheckLimits { entries: ATTRIBUTE_WALK_ENTRIES, time: ATTRIBUTE_CHECK_LIMIT }
    }
}

/// The ingest state of a commit: the server's side of
/// `hr_proto::v1::IngestState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitState {
    /// Ingested: its root tree.
    Ingested(Oid),
    /// In the mirror, not ingested.
    Pending,
    /// The mirror holds no commit with this id.
    Unknown,
    /// Refused for lazy mounting, with the reason.
    Refused(String),
}

/// Why a commit is to be ingested: which queue it joins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// The new commit of a watched ref. Served first.
    Watched,
    /// A commit a node asked for by id.
    OnDemand,
}

impl Priority {
    fn name(self) -> &'static str {
        match self {
            Priority::Watched => "watched",
            Priority::OnDemand => "on_demand",
        }
    }
}

/// The LFS policy of a server store, from `service.resolve_lfs`:
/// `Resolve` over the mirror's own git-lfs storage, or `Pointer`. A
/// store is bound to the policy it was first opened with.
#[must_use]
pub fn lfs_policy(resolve_lfs: bool, mirror: &Path) -> LfsPolicy {
    if resolve_lfs {
        LfsPolicy::Resolve { lfs_dir: mirror.join("lfs") }
    } else {
        LfsPolicy::Pointer
    }
}

/// What the ingest worker is built from.
pub struct IngestDeps {
    /// The store the worker writes and the service reads.
    pub store: Arc<IngestStore>,
    /// The mirror commits are read from and attributes are judged in.
    pub mirror: Mirror,
    /// The commit table file, `<state>/commits`.
    pub commits: PathBuf,
    /// The server's counters (`server.ingest.*`).
    pub counters: Arc<Counters>,
    /// The server's event sink: one `server.ingest` event per commit.
    pub events: Arc<dyn EventSink>,
    /// The bounds of one attribute check.
    pub check: CheckLimits,
}

impl std::fmt::Debug for IngestDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestDeps").field("commits", &self.commits).finish_non_exhaustive()
    }
}

/// The verdict of an ingested commit.
#[derive(Debug, Clone)]
struct Judged {
    root: Oid,
    refusal: Option<String>,
}

impl Judged {
    fn state(&self) -> CommitState {
        match &self.refusal {
            None => CommitState::Ingested(self.root),
            Some(reason) => CommitState::Refused(reason.clone()),
        }
    }

    fn encode(&self, commit: &Oid) -> Vec<u8> {
        let reason = self.refusal.as_deref().unwrap_or_default();
        let mut body = Vec::with_capacity(41 + reason.len());
        body.extend_from_slice(commit.as_bytes());
        body.extend_from_slice(self.root.as_bytes());
        body.push(u8::from(self.refusal.is_some()));
        body.extend_from_slice(reason.as_bytes());
        body
    }

    fn decode(body: &[u8]) -> Option<(Oid, Judged)> {
        let (fixed, reason) = body.split_at_checked(41)?;
        let commit = Oid::from_slice(&fixed[..20]).ok()?;
        let root = Oid::from_slice(&fixed[20..40]).ok()?;
        let refusal = match fixed[40] {
            0 if reason.is_empty() => None,
            1 => Some(std::str::from_utf8(reason).ok()?.to_owned()),
            _ => return None,
        };
        Some((commit, Judged { root, refusal }))
    }
}

/// The commit table: the file and what it holds.
#[derive(Debug)]
struct Table {
    log: RecordLog,
    commits: HashMap<Oid, Judged>,
    /// The commit most recently accepted: the base of an attribute
    /// check when the first parent is not one.
    last_accepted: Option<Oid>,
}

impl Table {
    fn open(path: &Path, void: bool) -> Result<Table, ServerError> {
        let (log, bodies) = RecordLog::open(path, COMMIT_TABLE_FILE)?;
        let mut table = Table { log, commits: HashMap::new(), last_accepted: None };
        if void {
            table.log.rewrite(&[])?;
            return Ok(table);
        }
        for body in &bodies {
            let (commit, judged) = Judged::decode(body).ok_or(DurableError::Damaged {
                kind: COMMIT_TABLE_FILE.name,
                what: "record body",
            })?;
            table.remember(commit, judged);
        }
        Ok(table)
    }

    fn remember(&mut self, commit: Oid, judged: Judged) {
        if judged.refusal.is_none() {
            self.last_accepted = Some(commit);
        }
        self.commits.insert(commit, judged);
    }

    /// The root tree of an accepted commit.
    fn accepted_root(&self, commit: &Oid) -> Option<Oid> {
        self.commits.get(commit).filter(|judged| judged.refusal.is_none()).map(|judged| judged.root)
    }
}

/// How an ingest that callers waited for ended, in a form every waiter
/// can take a copy of.
#[derive(Debug, Clone)]
struct Failure {
    kind: ErrorKind,
    code: &'static str,
    detail: String,
}

impl Failure {
    fn of(error: &ServerError) -> Failure {
        Failure { kind: error.kind(), code: error.code(), detail: error.to_string() }
    }

    fn into_error(self, commit: &Oid) -> ServerError {
        ServerError::IngestFailed {
            commit: commit.to_string(),
            detail: self.detail,
            kind: self.kind,
            code: self.code,
        }
    }
}

/// Where the callers that wait for one commit meet its result. A plain
/// thread waits on the condition variable; a call of the service waits
/// on the channel, which holds no thread.
#[derive(Debug)]
struct Slot {
    done: Mutex<Option<Result<CommitState, Failure>>>,
    ready: Condvar,
    /// Whether `done` holds the result.
    completed: tokio::sync::watch::Sender<bool>,
}

impl Default for Slot {
    fn default() -> Slot {
        Slot {
            done: Mutex::new(None),
            ready: Condvar::new(),
            completed: tokio::sync::watch::Sender::new(false),
        }
    }
}

impl Slot {
    fn complete(&self, result: Result<CommitState, Failure>) {
        *self.done.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
        self.ready.notify_all();
        self.completed.send_replace(true);
    }

    /// The result, or `None` when `deadline` passes first. Holds no
    /// thread while it waits.
    async fn wait_async(&self, deadline: Option<Instant>) -> Option<Result<CommitState, Failure>> {
        let mut completed = self.completed.subscribe();
        let done = completed.wait_for(|completed| *completed);
        match deadline {
            // The slot owns the sender: the wait ends with the result.
            None => drop(done.await),
            Some(deadline) => {
                tokio::time::timeout_at(deadline.into(), done).await.ok()?.ok()?;
            }
        }
        self.done.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The result. Blocks until it is there.
    fn wait(&self) -> Result<CommitState, Failure> {
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(result) = done.as_ref() {
                return result.clone();
            }
            done = self.ready.wait(done).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[derive(Debug, Default)]
struct Queues {
    watched: VecDeque<Oid>,
    on_demand: VecDeque<Oid>,
    /// One slot per commit that is queued or being ingested.
    slots: HashMap<Oid, Arc<Slot>>,
    started: bool,
    stopping: bool,
}

/// What the worker thread does next.
enum Next {
    Job(Oid, Priority),
    /// Nothing is queued and the store has new runs: maintain it.
    Idle,
    Stop,
}

struct Inner {
    store: Arc<IngestStore>,
    mirror: Mirror,
    table: RwLock<Table>,
    counters: Arc<Counters>,
    events: Arc<dyn EventSink>,
    queues: Mutex<Queues>,
    wake: Condvar,
    check: CheckLimits,
    /// A handle on the mirror for [`IngestWorker::state`], opened on
    /// first use and kept: a handle reads what later fetches bring (the
    /// test `a_handle_opened_before_a_fetch_reads_what_the_fetch_brought`).
    reader: Mutex<Option<SourceRepo>>,
}

/// The ingest worker over a mirror and the server store. Concrete: the
/// service's tests run it over fixture repositories, where an ingest
/// takes milliseconds.
pub struct IngestWorker {
    inner: Arc<Inner>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for IngestWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestWorker").field("mirror", &self.inner.mirror).finish_non_exhaustive()
    }
}

impl IngestWorker {
    /// A worker that writes `deps.store`. Opens the commit table; starts
    /// no thread until the first request.
    pub fn open(deps: IngestDeps) -> Result<IngestWorker, ServerError> {
        // A store that lost data cannot vouch for any earlier verdict.
        let table = Table::open(&deps.commits, deps.store.needs_repair())?;
        Ok(IngestWorker {
            inner: Arc::new(Inner {
                store: deps.store,
                mirror: deps.mirror,
                table: RwLock::new(table),
                counters: deps.counters,
                events: deps.events,
                queues: Mutex::new(Queues::default()),
                wake: Condvar::new(),
                check: deps.check,
                reader: Mutex::new(None),
            }),
            thread: Mutex::new(None),
        })
    }

    /// The store the worker writes and the service reads.
    #[must_use]
    pub fn store(&self) -> &Arc<IngestStore> {
        &self.inner.store
    }

    /// The state of a commit, without ingesting.
    pub fn state(&self, commit: &Oid) -> Result<CommitState, ServerError> {
        if let Some(state) = self.inner.judged(commit) {
            return Ok(state);
        }
        Ok(if self.inner.mirror_holds(commit)? {
            CommitState::Pending
        } else {
            CommitState::Unknown
        })
    }

    /// Ingest a commit if it is pending, and return its state when the
    /// ingest ends. Blocking. `priority` chooses the queue.
    pub fn ensure(&self, commit: &Oid, priority: Priority) -> Result<CommitState, ServerError> {
        if let Some(state) = self.inner.judged(commit) {
            return Ok(state);
        }
        let slot = self.inner.enqueue(commit, priority)?;
        self.start()?;
        slot.wait().map_err(|failure| failure.into_error(commit))
    }

    /// As [`IngestWorker::ensure`], for a call of the service: the wait
    /// for the ingest holds no thread, so any number of calls can wait
    /// for one commit, and it is no longer than `deadline`: a commit
    /// whose ingest has not ended by then is `Pending`, and its ingest
    /// goes on.
    pub async fn ensure_async(
        &self,
        commit: &Oid,
        priority: Priority,
        deadline: Option<Instant>,
    ) -> Result<CommitState, ServerError> {
        if let Some(state) = self.inner.judged(commit) {
            return Ok(state);
        }
        let slot = self.inner.enqueue(commit, priority)?;
        self.start()?;
        match slot.wait_async(deadline).await {
            Some(Ok(state)) => Ok(state),
            Some(Err(failure)) => Err(failure.into_error(commit)),
            None => Ok(CommitState::Pending),
        }
    }

    /// Start the worker thread if it is not running.
    fn start(&self) -> Result<(), ServerError> {
        let mut thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner);
        let mut queues = self.inner.queues.lock().unwrap_or_else(PoisonError::into_inner);
        if queues.started {
            return Ok(());
        }
        let inner = Arc::clone(&self.inner);
        let handle = std::thread::Builder::new()
            .name("hr-ingest".into())
            .spawn(move || inner.run())
            .map_err(|error| ServerError::Task {
                what: "the ingest thread",
                detail: error.to_string(),
            })?;
        queues.started = true;
        *thread = Some(handle);
        Ok(())
    }
}

impl Drop for IngestWorker {
    /// Stops the worker after the ingest it is in. Callers still waiting
    /// are told the server is stopping.
    fn drop(&mut self) {
        self.inner.queues.lock().unwrap_or_else(PoisonError::into_inner).stopping = true;
        self.inner.wake.notify_all();
        let thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(thread) = thread {
            // A worker that panicked has nothing left to hand over.
            let _ = thread.join();
        }
        let slots = std::mem::take(
            &mut self.inner.queues.lock().unwrap_or_else(PoisonError::into_inner).slots,
        );
        for slot in slots.into_values() {
            slot.complete(Err(Failure::of(&ServerError::Stopping)));
        }
    }
}

/// Whether `error` says that `commit` names no commit in the mirror.
fn names_no_commit(error: &IngestError, commit: &Oid) -> bool {
    match error {
        IngestError::ObjectMissing { oid, .. } | IngestError::ObjectKindMismatch { oid, .. } => {
            oid == commit
        }
        _ => false,
    }
}

impl Inner {
    fn judged(&self, commit: &Oid) -> Option<CommitState> {
        let table = self.table.read().unwrap_or_else(PoisonError::into_inner);
        table.commits.get(commit).map(Judged::state)
    }

    /// Whether the mirror holds a commit with this id.
    fn mirror_holds(&self, commit: &Oid) -> Result<bool, ServerError> {
        if !self.mirror.exists() {
            return Ok(false);
        }
        let mut reader = self.reader.lock().unwrap_or_else(PoisonError::into_inner);
        let repo = match reader.take() {
            Some(repo) => repo,
            None => SourceRepo::open_with_git(self.mirror.path(), self.mirror.git())?,
        };
        let held = match repo.commit(commit) {
            Ok(_) => Ok(true),
            Err(error) if names_no_commit(&error, commit) => Ok(false),
            Err(error) => Err(error.into()),
        };
        *reader = Some(repo);
        held
    }

    /// Queue a commit and return the slot its result arrives in. A
    /// commit that is already queued keeps its slot; asked for as
    /// watched, it also joins the watched queue.
    fn enqueue(&self, commit: &Oid, priority: Priority) -> Result<Arc<Slot>, ServerError> {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        if queues.stopping {
            return Err(ServerError::Stopping);
        }
        let known = queues.slots.get(commit).cloned();
        let slot = known.clone().unwrap_or_default();
        match priority {
            Priority::Watched if !queues.watched.contains(commit) => {
                queues.watched.push_back(*commit);
            }
            Priority::OnDemand if known.is_none() => queues.on_demand.push_back(*commit),
            Priority::Watched | Priority::OnDemand => {}
        }
        queues.slots.insert(*commit, Arc::clone(&slot));
        drop(queues);
        self.wake.notify_all();
        Ok(slot)
    }

    /// The next job: a watched commit before any on-demand one. Blocks
    /// while there is none. With `dirty`, the store has runs that were
    /// not merged yet, and the wait ends as `Idle` once nothing arrived
    /// for [`MAINTAIN_IDLE`].
    fn next(&self, dirty: bool) -> Next {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if queues.stopping {
                return Next::Stop;
            }
            let job = match queues.watched.pop_front() {
                Some(commit) => Some((commit, Priority::Watched)),
                None => queues.on_demand.pop_front().map(|commit| (commit, Priority::OnDemand)),
            };
            match job {
                // A commit that left through the other queue has no slot.
                Some((commit, _)) if !queues.slots.contains_key(&commit) => {}
                Some((commit, priority)) => return Next::Job(commit, priority),
                None if dirty => {
                    let (woken, waited) = self
                        .wake
                        .wait_timeout(queues, MAINTAIN_IDLE)
                        .unwrap_or_else(PoisonError::into_inner);
                    queues = woken;
                    let idle = queues.watched.is_empty() && queues.on_demand.is_empty();
                    if waited.timed_out() && idle && !queues.stopping {
                        return Next::Idle;
                    }
                }
                None => queues = self.wake.wait(queues).unwrap_or_else(PoisonError::into_inner),
            }
        }
    }

    fn finish(&self, commit: &Oid, result: Result<CommitState, ServerError>) {
        let result = result.map_err(|error| {
            let event = Event::ok(PROCESS, op::SERVER_INGEST, nanos(unix_now()), 0).failed(&error);
            self.events.emit(&Event { commit: Some(commit.to_string()), ..event });
            Failure::of(&error)
        });
        let slot = self.queues.lock().unwrap_or_else(PoisonError::into_inner).slots.remove(commit);
        if let Some(slot) = slot {
            slot.complete(result);
        }
    }

    /// The worker thread.
    fn run(&self) {
        let mut dirty = 0u32;
        // Until the mirror exists and opens, a job has nothing to read.
        let (repo, first) = loop {
            let Some(job) = self.wait_job(&mut dirty) else { return };
            if !self.mirror.exists() {
                self.finish(&job.0, Ok(CommitState::Unknown));
                continue;
            }
            match SourceRepo::open_with_git(self.mirror.path(), self.mirror.git()) {
                Ok(repo) => break (repo, job),
                Err(error) => self.finish(&job.0, Err(error.into())),
            }
        };
        // One handle on the mirror and one ingester from here on.
        let mut ingester = Ingester::new(&repo, &self.store, IngestOptions::default());
        let mut job = Some(first);
        loop {
            let (commit, priority) = match job.take() {
                Some(job) => job,
                None => match self.wait_job(&mut dirty) {
                    Some(job) => job,
                    None => return,
                },
            };
            let result = self.process(&repo, &mut ingester, &commit, priority);
            self.finish(&commit, result);
            dirty += 1;
            if dirty >= MAINTAIN_EVERY {
                self.maintain();
                dirty = 0;
            }
        }
    }

    /// The next job, after any maintenance that is due. `None` when the
    /// worker is to stop.
    fn wait_job(&self, dirty: &mut u32) -> Option<(Oid, Priority)> {
        loop {
            match self.next(*dirty > 0) {
                Next::Job(commit, priority) => return Some((commit, priority)),
                Next::Idle => {
                    self.maintain();
                    *dirty = 0;
                }
                Next::Stop => return None,
            }
        }
    }

    /// Keep lookups in the store cheap: `hr-ingest` leaves one run and
    /// one segment per batch, and its owner merges them between ingests.
    /// One `server.ingest` event with no commit and the field
    /// `maintenance` says that a pass ended and what it merged.
    fn maintain(&self) {
        let started = Instant::now();
        let event = |took| Event::ok(PROCESS, op::SERVER_INGEST, nanos(unix_now()), nanos(took));
        match self.store.maintain() {
            Ok(done) => {
                let mut event = event(started.elapsed());
                let fields: [(&str, serde_json::Value); 4] = [
                    ("maintenance", true.into()),
                    ("tree_runs_merged", done.trees.merged_runs.into()),
                    ("blob_segments_merged", done.blobs.merged_segments.into()),
                    ("lost_data", done.lost_data().into()),
                ];
                event.fields.extend(fields.map(|(name, value)| (name.to_owned(), value)));
                self.events.emit(&event);
            }
            Err(error) => {
                let mut event = event(started.elapsed()).failed(&ServerError::from(error));
                event.fields.insert("maintenance".into(), true.into());
                self.events.emit(&event);
            }
        }
    }

    fn process(
        &self,
        repo: &SourceRepo,
        ingester: &mut Ingester<'_>,
        commit: &Oid,
        priority: Priority,
    ) -> Result<CommitState, ServerError> {
        if let Some(state) = self.judged(commit) {
            return Ok(state);
        }
        let info = match repo.commit(commit) {
            Ok(info) => info,
            Err(error) if names_no_commit(&error, commit) => return Ok(CommitState::Unknown),
            Err(error) => return Err(error.into()),
        };
        self.ingest(ingester, &info, priority)
    }

    fn ingest(
        &self,
        ingester: &mut Ingester<'_>,
        info: &CommitInfo,
        priority: Priority,
    ) -> Result<CommitState, ServerError> {
        let started = Instant::now();
        let stats = ingester.ingest_commit(&info.commit)?;
        let ingested = started.elapsed();
        let (refusal, asked) = self.judge(info)?;
        let judged = Judged { root: info.tree, refusal };
        {
            let mut table = self.table.write().unwrap_or_else(PoisonError::into_inner);
            table.log.append(&judged.encode(&info.commit), false)?;
            table.remember(info.commit, judged.clone());
        }
        let steps = [ingested, started.elapsed().saturating_sub(ingested)];
        self.report(info, priority, &stats, &judged, asked, steps);
        Ok(judged.state())
    }

    fn report(
        &self,
        info: &CommitInfo,
        priority: Priority,
        stats: &IngestStats,
        judged: &Judged,
        asked: usize,
        [ingest, attributes]: [std::time::Duration; 2],
    ) {
        let blobs = stats.blobs_inserted + stats.lfs_objects_inserted;
        self.counters.inc(Counter::ServerIngestCommits);
        self.counters.add(Counter::ServerIngestTrees, stats.trees_inserted);
        self.counters.add(Counter::ServerIngestBlobs, blobs);
        let total = ingest + attributes;
        let mut event = Event::ok(PROCESS, op::SERVER_INGEST, nanos(unix_now()), nanos(total));
        event.commit = Some(info.commit.to_string());
        for (name, duration) in [("ingest", ingest), ("attributes", attributes)] {
            event.steps.push(Step { name: name.into(), dur_ns: nanos(duration) });
        }
        for (counter, value) in [
            (Counter::ServerIngestCommits, 1),
            (Counter::ServerIngestTrees, stats.trees_inserted),
            (Counter::ServerIngestBlobs, blobs),
        ] {
            if value > 0 {
                event.counters.insert(counter.name().into(), value);
            }
        }
        let fields: [(&str, serde_json::Value); 7] = [
            ("priority", priority.name().into()),
            ("root_tree", info.tree.to_string().into()),
            ("trees_read", stats.trees_read.into()),
            ("blobs_read", stats.blobs_read.into()),
            ("blob_bytes", stats.blob_bytes.into()),
            ("attribute_paths", asked.into()),
            ("refused", judged.refusal.is_some().into()),
        ];
        event.fields.extend(fields.into_iter().map(|(name, value)| (name.to_owned(), value)));
        if let Some(reason) = &judged.refusal {
            event.fields.insert("refusal".into(), reason.as_str().into());
        }
        self.events.emit(&event);
    }

    /// The attribute check of a commit that was just ingested: the
    /// reason it is refused, if it is, and how many paths git was asked
    /// about. A check that goes over one of its bounds refuses the commit.
    fn judge(&self, info: &CommitInfo) -> Result<(Option<String>, usize), ServerError> {
        let trees = self.store.trees().snapshot();
        let base = {
            let table = self.table.read().unwrap_or_else(PoisonError::into_inner);
            let parent = info.first_parent.and_then(|parent| table.accepted_root(&parent));
            parent.or_else(|| table.last_accepted.and_then(|last| table.accepted_root(&last)))
        };
        let mut walk = PathWalk::new(&trees, self.check.entries);
        let mut walked = match base {
            Some(base) => walk.added(&info.tree, &base)?,
            None => Walked::AttributesDiffer,
        };
        if walked == Walked::AttributesDiffer {
            walk.paths.clear();
            walked = walk.all(&info.tree)?;
        }
        if walked == Walked::OverBudget {
            let reason = format!(
                "its attributes were not judged: the check reads at most {} tree entries, and \
                 this commit has more paths to ask about than that reaches",
                self.check.entries
            );
            return Ok((Some(reason), 0));
        }
        let asked = walk.paths.len();
        if asked == 0 {
            return Ok((None, 0));
        }
        match check_attributes(&self.mirror, &info.commit, &walk.paths, self.check.time) {
            Ok(refusal) => Ok((refusal, asked)),
            Err(ServerError::GitLate { limit, .. }) => {
                let reason = format!(
                    "its attributes were not judged: git check-attr did not answer for {asked} \
                     path(s) within {} s",
                    limit.as_secs_f32()
                );
                Ok((Some(reason), asked))
            }
            Err(error) => Err(error),
        }
    }
}

/// Collects the paths git must be asked about.
struct PathWalk<'s> {
    trees: &'s TreeSnapshot,
    prefix: Vec<u8>,
    paths: Vec<Vec<u8>>,
    /// Tree entries read so far, and how many may be read.
    read: usize,
    budget: usize,
    /// Directories, each with the base's directory beside it, that were
    /// walked to their end and gave no path: the same pair at another
    /// place gives none either.
    empty: HashSet<(Oid, Option<Oid>)>,
}

/// How a [`PathWalk`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Walked {
    /// The paths to ask about are all collected.
    Whole,
    /// A `.gitattributes` file differs between two directories that
    /// both trees have: the attributes of paths that did not change may
    /// have, and the whole commit is asked about.
    AttributesDiffer,
    /// The walk read as many tree entries as it may and is not done.
    OverBudget,
}

fn record_error(error: hr_store::RecordError) -> ServerError {
    ServerError::Store(hr_store::StoreError::from(error))
}

/// A directory a [`PathWalk`] is inside.
struct Level<'s> {
    new: TreeView<'s>,
    /// The base's directory at the same path. `None` where the base has
    /// none: then every file below is new.
    old: Option<TreeView<'s>>,
    next: usize,
    /// Bytes of the prefix above this directory.
    above: usize,
    /// The directory and the base's beside it, by id.
    pair: (Oid, Option<Oid>),
    /// Paths collected when the walk entered.
    paths_before: usize,
}

impl<'s> PathWalk<'s> {
    fn new(trees: &'s TreeSnapshot, budget: usize) -> PathWalk<'s> {
        PathWalk {
            trees,
            prefix: Vec::new(),
            paths: Vec::new(),
            read: 0,
            budget,
            empty: HashSet::new(),
        }
    }

    /// Every regular file below `tree`. Git converts no symlink and no
    /// submodule.
    fn all(&mut self, tree: &Oid) -> Result<Walked, ServerError> {
        self.collect(tree, None)
    }

    /// The regular files of `new` at paths where `old` has no file.
    fn added(&mut self, new: &Oid, old: &Oid) -> Result<Walked, ServerError> {
        self.collect(new, Some(old))
    }

    /// Open the directory `new` beside the base's `old`, below a prefix
    /// of `above` bytes. `None` when their `.gitattributes` files
    /// differ.
    fn level(
        &self,
        new: &Oid,
        old: Option<&Oid>,
        above: usize,
    ) -> Result<Option<Level<'s>>, ServerError> {
        let pair = (*new, old.copied());
        let new = self.trees.get(new)?;
        let old = old.map(|old| self.trees.get(old)).transpose()?;
        if let Some(old) = &old {
            let rules = |view: &TreeView<'_>| {
                view.lookup(ATTRIBUTES_FILE)
                    .map(|entry| entry.map(|entry| (*entry.oid(), entry.mode())))
                    .map_err(record_error)
            };
            if rules(&new)? != rules(old)? {
                return Ok(None);
            }
        }
        Ok(Some(Level { new, old, next: 0, above, pair, paths_before: self.paths.len() }))
    }

    /// The walk of [`PathWalk::all`] (no base) and [`PathWalk::added`].
    /// It keeps its own stack: a tree can be thousands of levels deep,
    /// and this runs on the one ingest thread.
    fn collect(&mut self, new: &Oid, old: Option<&Oid>) -> Result<Walked, ServerError> {
        self.prefix.clear();
        let Some(root) = self.level(new, old, 0)? else { return Ok(Walked::AttributesDiffer) };
        let mut stack = vec![root];
        while let Some(level) = stack.last_mut() {
            if level.next == level.new.len() {
                if self.paths.len() == level.paths_before {
                    self.empty.insert(level.pair);
                }
                self.prefix.truncate(level.above);
                stack.pop();
                continue;
            }
            if self.read >= self.budget {
                return Ok(Walked::OverBudget);
            }
            self.read += 1;
            let entry = level.new.entry(level.next).map_err(record_error)?;
            level.next += 1;
            let before = match &level.old {
                Some(old) => old.lookup(entry.name()).map_err(record_error)?,
                None => None,
            };
            let below = match (entry.kind(), before.map(|before| before.kind())) {
                // The directory is in both trees: only what differs
                // below it is looked at.
                (EntryKind::Tree, Some(EntryKind::Tree)) => {
                    let before = before.map(|before| *before.oid());
                    if before == Some(*entry.oid()) {
                        continue;
                    }
                    before
                }
                // A new directory: every path below it is new, and an
                // attribute file in it rules only those.
                (EntryKind::Tree, _) => None,
                // The path had a regular file before: its attributes are
                // what they were. Git converts no symlink and no
                // submodule.
                (EntryKind::File, Some(EntryKind::File))
                | (EntryKind::Symlink | EntryKind::Gitlink, _) => continue,
                (EntryKind::File, _) => {
                    let mut path = self.prefix.clone();
                    path.extend_from_slice(entry.name());
                    self.paths.push(path);
                    continue;
                }
            };
            // The same directory beside the same base directory, walked
            // before at another place, with no path to ask about.
            if self.empty.contains(&(*entry.oid(), below)) {
                continue;
            }
            // The name is cut off the prefix when the walk leaves the
            // directory.
            let above = self.prefix.len();
            self.prefix.extend_from_slice(entry.name());
            self.prefix.push(b'/');
            match self.level(entry.oid(), below.as_ref(), above)? {
                Some(opened) => stack.push(opened),
                None => return Ok(Walked::AttributesDiffer),
            }
        }
        Ok(Walked::Whole)
    }
}

/// Whether an attribute value asks for a working-tree conversion a
/// mount does not make. The values are those `git check-attr` prints:
/// `unspecified`, `set`, `unset`, or the value given, which can be
/// empty. The cases follow git's own reading of each attribute
/// (`convert.c`):
///
/// - `eol`: only `crlf` makes a checkout write other bytes.
/// - `ident`: only when set.
/// - `working-tree-encoding`: any encoding but UTF-8 re-encodes; set or
///   unset without a value makes stock git refuse the file, so it is
///   refused here too. Unspecified and the empty value do nothing.
/// - `filter`: a driver by name. `lfs` is the one a mount stands in for;
///   set, unset, unspecified and the empty value name no driver. Any
///   other name refuses: whether a worktree configures that driver is
///   not known here.
fn converts(attribute: &[u8], value: &[u8]) -> bool {
    let unspecified = value == b"unspecified" || value.is_empty();
    let no_value = unspecified || value == b"set" || value == b"unset";
    match attribute {
        b"eol" => value == b"crlf",
        b"ident" => value == b"set",
        b"working-tree-encoding" => {
            let utf8 = value.eq_ignore_ascii_case(b"utf-8") || value.eq_ignore_ascii_case(b"utf8");
            !unspecified && !utf8
        }
        b"filter" => !no_value && value != b"lfs",
        _ => false,
    }
}

/// At most `limit` bytes of `bytes`, as text.
fn quoted(bytes: &[u8], limit: usize) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(&bytes[..bytes.len().min(limit)])
}

/// A path for a refusal: whole when it fits [`REASON_PATH_BYTES`], or
/// its first bytes and how long it is. The reason is stored in a record
/// of the commit table and sent in a response; a path is as long as the
/// pusher made it.
fn quoted_path(path: &[u8]) -> String {
    if path.len() <= REASON_PATH_BYTES {
        return String::from_utf8_lossy(path).into_owned();
    }
    format!(
        "{}... (the first {REASON_PATH_BYTES} bytes of a path of {} bytes)",
        quoted(path, REASON_PATH_BYTES),
        path.len()
    )
}

/// Ask stock git for the attributes of `paths` in `commit`, and return
/// why the commit is refused, if any path converts. Git is given
/// `limit` to answer ([`ServerError::GitLate`] when it does not).
fn check_attributes(
    mirror: &Mirror,
    commit: &Oid,
    paths: &[Vec<u8>],
    limit: Duration,
) -> Result<Option<String>, ServerError> {
    let mut stdin = Vec::with_capacity(paths.iter().map(|path| path.len() + 1).sum());
    for path in paths {
        stdin.extend_from_slice(path);
        stdin.push(0);
    }
    let source = commit.to_string();
    let mut args = vec!["check-attr", "--source", &source, "-z", "--stdin"];
    args.extend(ATTRIBUTES);
    let out = mirror.run_within(Some(mirror.path()), &args, &stdin, limit)?;
    // `path NUL attribute NUL value NUL`, one triple per path and
    // attribute.
    let mut fields = out.split(|byte| *byte == 0);
    let mut answers = 0usize;
    let mut refused = 0usize;
    let mut first: Option<String> = None;
    let mut last_refused: Option<&[u8]> = None;
    while let (Some(path), Some(attribute), Some(value)) =
        (fields.next(), fields.next(), fields.next())
    {
        answers += 1;
        if !converts(attribute, value) {
            continue;
        }
        if last_refused != Some(path) {
            refused += 1;
            last_refused = Some(path);
        }
        first.get_or_insert_with(|| {
            format!(
                "{} has {}={}",
                quoted_path(path),
                String::from_utf8_lossy(attribute),
                quoted(value, REASON_PATH_BYTES)
            )
        });
    }
    // A short answer must not read as "no conversion".
    if answers != paths.len() * ATTRIBUTES.len() {
        return Err(ServerError::Git {
            args: args.join(" "),
            detail: format!(
                "{answers} answers for {} paths and {} attributes",
                paths.len(),
                ATTRIBUTES.len()
            ),
        });
    }
    Ok(first.map(|first| {
        format!(
            "{refused} path(s) ask for a working-tree conversion other than LFS; the first: {first}"
        )
    }))
}

#[cfg(test)]
mod tests {
    use hr_api::event::MemorySink;
    use hr_testkit::{FixtureConfig, TempDir, generate_fixture};

    use super::*;

    /// A worker over a fetched fixture, its event sink, and the commits
    /// of the fixture's `main`, oldest first.
    fn worker(dir: &TempDir) -> (IngestWorker, Arc<MemorySink>, Vec<Oid>) {
        let upstream = dir.path().join("upstream");
        generate_fixture(&upstream, &FixtureConfig { seed: 7, files: 12, commits: 6 }).unwrap();
        let mirror = Mirror::new(&dir.path().join("mirror.git"), &upstream.to_string_lossy());
        mirror.fetch().unwrap();
        let tip =
            mirror.refs().unwrap().iter().find(|(name, _)| name == "refs/heads/main").unwrap().1;
        let repo = SourceRepo::open(mirror.path()).unwrap();
        let chain: Vec<Oid> =
            repo.first_parent_range(None, &tip).unwrap().iter().map(|info| info.commit).collect();
        let store =
            Arc::new(IngestStore::open(&dir.path().join("store"), LfsPolicy::Pointer).unwrap());
        let events = Arc::new(MemorySink::default());
        let worker = IngestWorker::open(IngestDeps {
            store,
            mirror,
            commits: dir.path().join("commits"),
            counters: Arc::new(Counters::new()),
            events: events.clone(),
            check: CheckLimits::default(),
        })
        .unwrap();
        (worker, events, chain)
    }

    /// The commits ingested so far, in order, each with its queue.
    fn ingested(events: &MemorySink) -> Vec<(String, String)> {
        events
            .events()
            .iter()
            .filter_map(|event| {
                let priority = event.fields.get("priority")?.as_str()?.to_owned();
                Some((event.commit.clone()?, priority))
            })
            .collect()
    }

    #[test]
    fn a_watched_commit_passes_every_queued_on_demand_commit() {
        let dir = TempDir::new("hr-server-ingest").unwrap();
        let (worker, events, chain) = worker(&dir);
        // Three commits nodes asked for are queued, the oldest (the one
        // with the most to read) first; then a watched ref moves. The
        // worker has not started: the order below is the queues' alone.
        let distant: Vec<Arc<Slot>> = chain[..3]
            .iter()
            .map(|commit| worker.inner.enqueue(commit, Priority::OnDemand).unwrap())
            .collect();
        let tip = chain[5];
        let watched = worker.inner.enqueue(&tip, Priority::Watched).unwrap();
        worker.start().unwrap();
        assert!(matches!(watched.wait(), Ok(CommitState::Ingested(_))));
        for slot in &distant {
            assert!(matches!(slot.wait(), Ok(CommitState::Ingested(_))));
        }
        let order = ingested(&events);
        let expected: Vec<(String, String)> = [(tip, "watched")]
            .into_iter()
            .chain(chain[..3].iter().map(|commit| (*commit, "on_demand")))
            .map(|(commit, queue)| (commit.to_string(), queue.to_owned()))
            .collect();
        assert_eq!(order, expected);
    }

    #[test]
    fn a_commit_queued_twice_has_one_slot_and_moves_up_when_a_ref_names_it() {
        let dir = TempDir::new("hr-server-ingest").unwrap();
        let (worker, events, chain) = worker(&dir);
        let first = worker.inner.enqueue(&chain[0], Priority::OnDemand).unwrap();
        let second = worker.inner.enqueue(&chain[1], Priority::OnDemand).unwrap();
        // The same commit again, by another node and then as the new
        // commit of a watched ref.
        let again = worker.inner.enqueue(&chain[1], Priority::OnDemand).unwrap();
        let as_ref = worker.inner.enqueue(&chain[1], Priority::Watched).unwrap();
        assert!(Arc::ptr_eq(&second, &again) && Arc::ptr_eq(&second, &as_ref));
        // A wait that reaches its deadline ends without a result, and
        // the commit stays queued. (The wait of a call of the service:
        // the blocking wait has no deadline.)
        let timer = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let asked = Instant::now();
        let deadline = asked + Duration::from_millis(200);
        assert!(timer.block_on(second.wait_async(Some(deadline))).is_none());
        assert!(asked.elapsed() >= Duration::from_millis(200), "{:?}", asked.elapsed());
        worker.start().unwrap();
        assert!(matches!(first.wait(), Ok(CommitState::Ingested(_))));
        assert!(matches!(second.wait(), Ok(CommitState::Ingested(_))));
        // And one that has its result before the deadline ends with it.
        let far = Some(Instant::now() + Duration::from_secs(600));
        assert!(matches!(timer.block_on(second.wait_async(far)), Some(Ok(_))));
        let order = ingested(&events);
        assert_eq!(
            order,
            [
                (chain[1].to_string(), "watched".to_owned()),
                (chain[0].to_string(), "on_demand".to_owned())
            ],
            "ingested once, in the watched queue"
        );
        // What is ingested is answered from the table, with no queue.
        assert!(matches!(
            worker.ensure(&chain[1], Priority::OnDemand),
            Ok(CommitState::Ingested(_))
        ));
        assert_eq!(ingested(&events).len(), 2);
    }

    #[test]
    fn a_stopping_worker_tells_its_waiters() {
        let dir = TempDir::new("hr-server-ingest").unwrap();
        let (worker, _events, chain) = worker(&dir);
        let slot = worker.inner.enqueue(&chain[0], Priority::OnDemand).unwrap();
        let inner = Arc::clone(&worker.inner);
        drop(worker);
        let Err(failure) = slot.wait() else { panic!("a worker that was dropped ingested") };
        assert_eq!(failure.kind, ErrorKind::Unavailable);
        assert_eq!(failure.code, "server.stopping");
        assert!(matches!(inner.enqueue(&chain[1], Priority::Watched), Err(ServerError::Stopping)));
    }

    #[test]
    fn states_follow_the_mirror_and_the_table() {
        let dir = TempDir::new("hr-server-ingest").unwrap();
        let (worker, _events, chain) = worker(&dir);
        let absent = Oid::from_bytes([0x42; 20]);
        assert_eq!(worker.state(&chain[2]).unwrap(), CommitState::Pending);
        assert_eq!(worker.state(&absent).unwrap(), CommitState::Unknown);
        assert_eq!(worker.ensure(&absent, Priority::OnDemand).unwrap(), CommitState::Unknown);
        let CommitState::Ingested(root) = worker.ensure(&chain[2], Priority::OnDemand).unwrap()
        else {
            panic!("a commit of the mirror is ingested")
        };
        assert_eq!(worker.state(&chain[2]).unwrap(), CommitState::Ingested(root));
        // A tree is not a commit, whoever asks.
        assert_eq!(worker.state(&root).unwrap(), CommitState::Unknown);
        assert_eq!(worker.ensure(&root, Priority::OnDemand).unwrap(), CommitState::Unknown);
    }

    #[test]
    fn the_lfs_policy_follows_the_configuration() {
        let mirror = Path::new("/var/lib/hyperrepo-server/mirror.git");
        assert_eq!(lfs_policy(false, mirror), LfsPolicy::Pointer);
        assert_eq!(lfs_policy(true, mirror), LfsPolicy::Resolve { lfs_dir: mirror.join("lfs") });
    }

    #[test]
    fn only_conversions_a_mount_does_not_make_refuse() {
        for (attribute, value, refuses) in [
            ("eol", "crlf", true),
            ("eol", "lf", false),
            ("eol", "unspecified", false),
            ("ident", "set", true),
            ("ident", "unset", false),
            ("ident", "unspecified", false),
            ("working-tree-encoding", "UTF-16", true),
            ("working-tree-encoding", "set", true),
            ("working-tree-encoding", "unset", true),
            ("working-tree-encoding", "utf-8", false),
            ("working-tree-encoding", "UTF8", false),
            ("working-tree-encoding", "", false),
            ("working-tree-encoding", "unspecified", false),
            ("filter", "lfs", false),
            ("filter", "crypt", true),
            // No driver is named: git converts nothing.
            ("filter", "", false),
            ("filter", "set", false),
            ("filter", "unset", false),
            ("filter", "unspecified", false),
            ("text", "auto", false),
        ] {
            assert_eq!(
                converts(attribute.as_bytes(), value.as_bytes()),
                refuses,
                "{attribute}={value}"
            );
        }
    }

    #[test]
    fn a_refusal_quotes_a_path_in_bounded_words() {
        assert_eq!(quoted_path(b"docs/a.txt"), "docs/a.txt");
        let exact = vec![b'p'; REASON_PATH_BYTES];
        assert_eq!(quoted_path(&exact).len(), REASON_PATH_BYTES);
        let long = vec![b'p'; 72_305];
        let shown = quoted_path(&long);
        assert!(shown.starts_with(&"p".repeat(REASON_PATH_BYTES)));
        assert!(shown.ends_with("(the first 1024 bytes of a path of 72305 bytes)"), "{shown}");
        // Bytes that are not UTF-8 become replacement characters, three
        // bytes each: still far below a record of the commit table.
        let wide = quoted_path(&vec![0xff; 100_000]);
        assert!(wide.len() < 4 * REASON_PATH_BYTES, "{} bytes", wide.len());
        let judged =
            Judged { root: Oid::ZERO, refusal: Some(format!("1 path(s): {wide} has eol=crlf")) };
        assert!(judged.encode(&Oid::ZERO).len() < crate::log::MAX_BODY);
        assert_eq!(quoted(b"crlf", 2), "cr");
    }

    #[test]
    fn a_verdict_round_trips_and_damage_does_not_decode() {
        let commit = Oid::from_bytes([1; 20]);
        for refusal in [None, Some("3 path(s) ask for it".to_owned())] {
            let judged = Judged { root: Oid::from_bytes([2; 20]), refusal: refusal.clone() };
            let body = judged.encode(&commit);
            let (read_commit, read) = Judged::decode(&body).unwrap();
            assert_eq!(read_commit, commit);
            assert_eq!((read.root, read.refusal), (judged.root, refusal));
            assert!(Judged::decode(&body[..40]).is_none());
        }
        let mut body = Judged { root: Oid::ZERO, refusal: None }.encode(&commit);
        body[40] = 2;
        assert!(Judged::decode(&body).is_none());
    }
}
