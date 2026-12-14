//! Upkeep: the loop that joins the mirror, ingest and the ref log.
//!
//! One pass ([`Upkeep::poll_once`]) is a fetch and a sync:
//!
//! 1. **Fetch.** One stock `git fetch` of the mirror, then the mirror's
//!    branches and tags are read into memory, each peeled to its commit.
//!    `ResolveRef` answers ref names from that table. A ref whose name
//!    is not UTF-8 is not in it (the protocol cannot name it); the
//!    fetch's event counts those in `refs_not_utf8`.
//! 2. **Sync.** Every watched ref whose commit in the mirror is not the
//!    commit the ref log last published for it is ingested, in the
//!    watched queue, and then published. A watched ref the mirror no
//!    longer has is published as deleted, once a fetch of this process
//!    has ended well. A watched ref that is where
//!    the ref log says, and whose commit the commit table does not
//!    know, is ingested again and not published again.
//!
//! The sync compares two states and publishes their difference; it does
//! not replay what a fetch printed. A crash between a fetch and a
//! publish therefore loses no event: the next start finds the same
//! difference. An event is published only after its commit's ingest; a
//! watched ref that moves to a refused commit stays at its old commit
//! in the log, and the refusal is in the event log and in what
//! `ResolveRef` answers for the commit.
//!
//! The commit an event names was mountable when the event was
//! published. The ref log outlives what it rests on in two cases: the
//! commit table is not synced and can lose its last records in a power
//! loss, and a store that reports damage at open voids the whole table.
//! After either, the ref log names commits the server calls pending.
//! The sync ingests again the commit each watched ref is at, and the
//! loop runs one sync before its first fetch, so that this does not
//! wait for upstream. A commit that only an earlier
//! event of the log names is not ingested again by upkeep: the replay
//! window holds up to 100,000 events, and a start that ingested each
//! before its first fetch would keep every ref from moving for as long.
//! Such a commit is ingested when a node asks for it (`ResolveRef` with
//! `ingest`), as any commit that is not ingested. Until its ingest the
//! server answers `PENDING` for a commit the table lost and refuses a
//! `GetTrees` that names it: it fails closed.
//!
//! A pass runs on a poll every `service.poll_interval_ms`, at once when
//! poked, and as a fetch-through when a node asks for a ref or commit
//! the mirror lacks ([`Upkeep::fetch`]). Fetches are serialized, and a
//! caller that waited while a fetch started and ended takes that fetch
//! as its own, with its result: a burst of unknown names costs one
//! fetch, and when that fetch failed every caller of the burst fails
//! with its failure. A fetch that does not end within the mirror's
//! limit is stopped (`crate::mirror::FETCH_LIMIT`), so a pass always
//! ends.
//!
//! Locks: the fetch lock is held over the git subprocess and nothing
//! else waits on it but other fetches. The ref table lock is held only
//! to read or replace the map. The sync lock orders passes; ingest and
//! the ref log are called under it and take their own locks inside.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use hr_api::event::{Event, EventSink, op};
use hr_common::error::Classify;
use hr_common::{Counter, Counters};
use hr_core::Oid;

use crate::ingest::{CommitState, IngestWorker, Priority};
use crate::mirror::Mirror;
use crate::refs::{LoggedEvent, RefHub, check_patterns, matches_any};
use crate::{PROCESS, ServerError, nanos, unix_now};

/// What upkeep is built from.
pub struct UpkeepDeps {
    /// The mirror.
    pub mirror: Mirror,
    /// Ingest.
    pub ingest: Arc<IngestWorker>,
    /// The ref log.
    pub refs: Arc<RefHub>,
    /// Ref patterns that are ingested and published as they move
    /// (`service.watched_refs`).
    pub watched: Vec<String>,
    /// The server's counters.
    pub counters: Arc<Counters>,
    /// The server's event sink.
    pub events: Arc<dyn EventSink>,
}

impl std::fmt::Debug for UpkeepDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpkeepDeps").field("watched", &self.watched).finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct Signal {
    poked: bool,
    stopped: bool,
}

/// Why the last fetch failed, for the callers that take that fetch as
/// their own: every one of them reports the same failure.
#[derive(Debug, Clone)]
struct FetchFailure {
    kind: hr_common::error::ErrorKind,
    code: &'static str,
    detail: String,
}

/// The upkeep of one server.
pub struct Upkeep {
    deps: UpkeepDeps,
    /// Branches and tags of the mirror, each with its commit.
    table: RwLock<BTreeMap<String, Oid>>,
    /// The turn to fetch, and how the last fetch that ended failed
    /// (`None` when it ended well, or when none ran).
    fetch: Mutex<Option<FetchFailure>>,
    /// Whether a fetch of this process has ended well.
    fetched: AtomicBool,
    /// Fetches started so far.
    fetches: AtomicU64,
    sync: Mutex<()>,
    signal: Mutex<Signal>,
    wake: Condvar,
}

impl std::fmt::Debug for Upkeep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upkeep").field("deps", &self.deps).finish_non_exhaustive()
    }
}

impl Upkeep {
    /// Upkeep over its parts. Reads the refs of a mirror that exists, so
    /// that names resolve before the first fetch. Fails when a watched
    /// ref is not a ref pattern (`crate::refs::check_pattern`).
    pub fn new(deps: UpkeepDeps) -> Result<Upkeep, ServerError> {
        check_patterns("service.watched_refs", &deps.watched)?;
        let table = if deps.mirror.exists() {
            deps.mirror.refs()?.into_iter().collect()
        } else {
            BTreeMap::new()
        };
        Ok(Upkeep {
            deps,
            table: RwLock::new(table),
            fetch: Mutex::new(None),
            fetched: AtomicBool::new(false),
            fetches: AtomicU64::new(0),
            sync: Mutex::new(()),
            signal: Mutex::new(Signal::default()),
            wake: Condvar::new(),
        })
    }

    /// The commit a branch or tag of the mirror names, as of the last
    /// fetch.
    #[must_use]
    pub fn resolve(&self, name: &str) -> Option<Oid> {
        self.table.read().unwrap_or_else(PoisonError::into_inner).get(name).copied()
    }

    /// One fetch from upstream, unless a fetch started and ended while
    /// this call waited for its turn. Blocking.
    pub fn fetch(&self) -> Result<(), ServerError> {
        self.fetch_after(self.fetches())
    }

    /// Fetches started so far: what a caller notes before it waits for
    /// a turn to fetch ([`Upkeep::fetch_after`]).
    #[must_use]
    pub fn fetches(&self) -> u64 {
        self.fetches.load(Ordering::Acquire)
    }

    /// One fetch from upstream, unless a fetch has started since the
    /// caller saw `seen` fetches: that fetch is its own, with its
    /// result. When it failed, this call fails with
    /// [`ServerError::FetchFailed`], which keeps the kind, code and
    /// message of that failure: the caller was not told what upstream
    /// has. Blocking, for as long as the fetch before it and its own
    /// take.
    pub fn fetch_after(&self, seen: u64) -> Result<(), ServerError> {
        let mut turn = self.fetch.lock().unwrap_or_else(PoisonError::into_inner);
        if self.fetches.load(Ordering::Acquire) > seen {
            // The turn is held, so every fetch that started has ended,
            // and the last of them started after this caller looked.
            return match turn.clone() {
                None => Ok(()),
                Some(failure) => Err(ServerError::FetchFailed {
                    detail: failure.detail,
                    kind: failure.kind,
                    code: failure.code,
                }),
            };
        }
        self.fetches.fetch_add(1, Ordering::AcqRel);
        let started = Instant::now();
        let result = self.deps.mirror.fetch().and_then(|moved| {
            let refs = self.deps.mirror.read_refs()?;
            let table: BTreeMap<String, Oid> = refs.named.into_iter().collect();
            *self.table.write().unwrap_or_else(PoisonError::into_inner) = table;
            self.fetched.store(true, Ordering::Release);
            Ok((moved, refs.not_utf8))
        });
        self.deps.counters.inc(Counter::ServerMirrorFetches);
        let mut event =
            Event::ok(PROCESS, op::MIRROR_UPKEEP, nanos(unix_now()), nanos(started.elapsed()));
        event.counters.insert(Counter::ServerMirrorFetches.name().into(), 1);
        match &result {
            Ok((moved, not_utf8)) => {
                event.fields.insert("moved_refs".into(), (*moved).into());
                if *not_utf8 > 0 {
                    // Said at every fetch for as long as they are there:
                    // such a ref is never announced or resolved by name.
                    event.fields.insert("refs_not_utf8".into(), (*not_utf8).into());
                }
                self.deps.events.emit(&event);
            }
            Err(error) => self.deps.events.emit(&event.failed(error)),
        }
        *turn = result.as_ref().err().map(|error| FetchFailure {
            kind: error.kind(),
            code: error.code(),
            detail: error.to_string(),
        });
        result.map(|_| ())
    }

    /// Ingest and publish every watched ref that is not where the ref
    /// log last said, and ingest again every watched ref that is there
    /// and whose commit the commit table lost. Returns the events
    /// published. Blocking. A ref that fails does not stop the others;
    /// the first failure is returned after all were tried.
    ///
    /// A watched ref the mirror no longer has is published as deleted
    /// only once a fetch of this process has ended well: until then
    /// the ref table is what the mirror held when the server started,
    /// which is nothing for a mirror that is not there yet, and that
    /// says nothing about upstream.
    pub fn sync(&self) -> Result<usize, ServerError> {
        let _pass = self.sync.lock().unwrap_or_else(PoisonError::into_inner);
        let mirror = self.table.read().unwrap_or_else(PoisonError::into_inner).clone();
        let published = self.deps.refs.tips();
        let watched = |name: &str| matches_any(&self.deps.watched, name);
        let mut events = 0usize;
        let mut failure = None;
        for (name, commit) in mirror.iter().filter(|(name, _)| watched(name)) {
            let old = published.get(name).copied();
            if old == Some(*commit) {
                // Published already. The commit table is derived and
                // not synced: when it lost the commit (a power loss, a
                // store that voided it), the commit the log names is
                // ingested again here. One lookup in memory otherwise.
                if let Err(error) = self.reingest(commit) {
                    failure.get_or_insert(error);
                }
                continue;
            }
            let root_tree = match self.deps.ingest.ensure(commit, Priority::Watched) {
                Ok(CommitState::Ingested(root_tree)) => root_tree,
                // Refused, or gone again: nothing mountable to announce.
                Ok(_) => continue,
                Err(error) => {
                    failure.get_or_insert(error);
                    continue;
                }
            };
            let moved = LoggedEvent {
                cursor: 0,
                name: name.clone(),
                old,
                new: Some(*commit),
                root_tree: Some(root_tree),
                ingested_unix_ms: u64::try_from(unix_now().as_millis()).unwrap_or(u64::MAX),
            };
            match self.publish(&moved) {
                Ok(()) => events += 1,
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        let fetched = self.fetched.load(Ordering::Acquire);
        for (name, old) in published.iter().filter(|(name, _)| fetched && watched(name)) {
            if mirror.contains_key(name) {
                continue;
            }
            let deleted = LoggedEvent {
                cursor: 0,
                name: name.clone(),
                old: Some(*old),
                new: None,
                root_tree: None,
                ingested_unix_ms: u64::try_from(unix_now().as_millis()).unwrap_or(u64::MAX),
            };
            match self.publish(&deleted) {
                Ok(()) => events += 1,
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(events),
        }
    }

    /// Ingest a published commit again if the commit table does not
    /// know it.
    fn reingest(&self, commit: &Oid) -> Result<(), ServerError> {
        if self.deps.ingest.state(commit)? == CommitState::Pending {
            self.deps.ingest.ensure(commit, Priority::Watched)?;
        }
        Ok(())
    }

    fn publish(&self, event: &LoggedEvent) -> Result<(), ServerError> {
        self.deps.refs.publish(event)?;
        self.deps.counters.inc(Counter::ServerRefEvents);
        Ok(())
    }

    /// One pass: a fetch, then a sync. Returns the events published.
    pub fn poll_once(&self) -> Result<usize, ServerError> {
        self.fetch()?;
        self.sync()
    }

    /// Run passes until [`Upkeep::stop`]: one at once, then one every
    /// `interval` and one whenever poked. `between` runs after each pass
    /// (the server sweeps its leases there). A failed pass is in the
    /// event log and the loop goes on: upstream may be back at the next.
    /// Before the first fetch one sync runs over what the mirror held
    /// at the start: what a lost commit table left pending at a watched
    /// ref, and what a crash between a fetch and a publish left
    /// unpublished, do not wait for upstream.
    pub fn run(&self, interval: Duration, between: &dyn Fn()) {
        self.note_failure(self.sync().err());
        loop {
            if self.signal.lock().unwrap_or_else(PoisonError::into_inner).stopped {
                return;
            }
            // A failed fetch is in the event log already, and it must
            // not keep a ref that arrived earlier from being published.
            let _ = self.fetch();
            self.note_failure(self.sync().err());
            between();
            let mut signal = self.signal.lock().unwrap_or_else(PoisonError::into_inner);
            let deadline = Instant::now() + interval;
            while !signal.poked && !signal.stopped {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
                if left.is_zero() {
                    break;
                }
                signal =
                    self.wake.wait_timeout(signal, left).unwrap_or_else(PoisonError::into_inner).0;
            }
            if signal.stopped {
                return;
            }
            signal.poked = false;
        }
    }

    fn note_failure(&self, failure: Option<ServerError>) {
        if let Some(error) = failure {
            self.deps
                .events
                .emit(&Event::ok(PROCESS, op::REF_EVENT, nanos(unix_now()), 0).failed(&error));
        }
    }

    /// Ask the loop for a pass now: after a fetch-through, or on a
    /// webhook.
    pub fn poke(&self) {
        self.signal.lock().unwrap_or_else(PoisonError::into_inner).poked = true;
        self.wake.notify_all();
    }

    /// End [`Upkeep::run`] after the pass it is in. A pass that is in
    /// a fetch ends when the fetch does: `crate::server::Server::stop`
    /// also stops the git process (`crate::mirror`, "How git is
    /// stopped").
    pub fn stop(&self) {
        self.signal.lock().unwrap_or_else(PoisonError::into_inner).stopped = true;
        self.wake.notify_all();
    }
}
