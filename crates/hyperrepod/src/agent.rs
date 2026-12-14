//! The agent: start, requests, hook answers.
//!
//! ## Start
//!
//! 1. Load the configuration; take `<node>/agent.lock` (flock). A second
//!    agent fails here.
//! 2. Open the tree store read-only. `Lifecycle::load`: scan the records,
//!    rebuild slots and names, read or draw the attach instance, make
//!    the common dir of a new volume.
//! 3. Probe the tier ([`crate::probe`]), with the highest tier of the
//!    loaded records as its floor. The outcome is the agent's
//!    [`TierState`]; it decides only whether creates are accepted, and
//!    changes only from "not ready" to a tier, never under a live
//!    worktree. When the probe is unavailable (snapfs is down) a
//!    background thread probes again with a back-off; nothing below
//!    waits for it.
//! 4. Run every reap `Lifecycle::load` returned: removals that were
//!    answered before the agent stopped are finished, or rolled back,
//!    before anything is mounted.
//! 5. After a new boot: delete condemned worktrees.
//! 6. `Lifecycle::attach(None)`: mount every `live` record that is not
//!    mounted over the current session, each in the tier of its record.
//!    Steps 4 to 6 are the whole of crash recovery.
//! 7. Open the seen set of every live worktree, bound to the boot id and
//!    the attach instance (ending epochs as the rules say).
//! 8. Bind `<run>/agent.sock` and start accepting: only now can a hook
//!    get an answer, and before now it exits non-zero, which is safe.
//! 9. Start the ref watch and its second stage, the mirror upkeep, the
//!    reap worker and the background worker.
//!
//! Steps 2 to 7 are [`Agent::recover`]; 1, 8 and 9 are the binary's.
//!
//! ## Threads and locks
//!
//! Threads: `crate::socket` (one per connection, with a lane for slow
//! requests), `crate::refs` (two), `crate::reaper` (two), mirror upkeep,
//! and the probe retry while it is needed.
//!
//! The lock rule has one home,
//! `docs/design/02-crates-and-interfaces.md`, section 11: no mutex is
//! held across a network call, a snapfs call, a git subprocess or a
//! store commit. The agent's mutexes, outermost first:
//!
//! 1. the worktree index (the live-commit map and the table of
//!    worktree cells): held for map updates only;
//! 2. one mutex per worktree: held for a state change and for one hook
//!    walk with its seen-set append, so that two git processes in one
//!    worktree get consistent tokens. Long operations hold the
//!    worktree's claim instead (`hr_worktree::lifecycle`, "Locks and
//!    claims");
//! 3. the template cache's map.
//!
//! The lifecycle's own index of records is a leaf below all three: the
//! lifecycle never calls out while it holds it.
//!
//! Two more mutexes order work and guard nothing a hook answer needs:
//! one lets a single thread drain the reap queue, one lets a single
//! probe use the probe's scratch directory. Both are taken with
//! `try_lock` only, so no thread ever waits for them.
//!
//! ## Which commits a create may use without asking snapfs
//!
//! The agent keeps the set of live commits in memory: the current commit
//! of each pinned ref, the base of each record, and the base of each
//! create in flight (added under the index mutex before the create
//! starts, dropped when its record exists or it failed). A create at a
//! live commit makes no network call and no snapfs call
//! (B-CREATE-NET-RPCS). A create at any other commit, also one the node
//! happens to hold, goes through `EnsureSnapshot`, which pins it
//! (`hr_api::snapfs`, "Pins"); the agent refreshes its tree store handle,
//! creates, and releases the pin once the record is written or the
//! create has failed. That is what makes a collection safe to run beside
//! creates without any lock between the two.
//!
//! The shortcut reads the bases of records in state `live` or `parked`
//! only. A record leaves those states (to `removing`) inside a request
//! of this agent, which takes its base out of the map before the reap is
//! queued; so no base is in the map whose record a reap may delete. The
//! map is rebuilt from the records after every operation that changes
//! states; a rebuild that lost a race leaves a base out, never in, and a
//! base that is left out costs one `EnsureSnapshot`.
//!
//! ## Who may ask what
//!
//! The socket is mode 0666 in a directory only the agent's user can
//! change. Peer credentials (`SO_PEERCRED`) decide: a hook query and
//! `Health`, `Remove`, `Fork` are allowed for the worktree's owner and
//! for root; `Create` makes a worktree owned by the caller; `Attach`,
//! `Detach`, `Prefetch`, `Shutdown` are root only; `Hello`, `List` (own
//! worktrees), `Doctor` and `Stats` are open. `hr status`, `hr eject` and
//! `hr salvage` are not requests: they run in the caller's process.
//!
//! In the rootless tier the socket reaches further than the mounts: the
//! same user outside the agent's namespace connects and is the one
//! identity, and sees no worktree. `Create` and `Fork`, which answer
//! with a path to work in, are refused for a caller that does not see
//! the node's mounts (`agent.caller_outside`, kind `unsupported`),
//! before anything is made. A caller inside the namespace with a
//! private copy of the mount table has those mounts and never gets a
//! later one: the new worktree is mounted, the caller is asked for at
//! its slot, and the creation is taken back when it does not see the
//! overlay there (`worktree.unseen`, kind `unsupported`). The other
//! requests answer such callers.
//!
//! ## Removals until the reap worker exists
//!
//! `Remove` answers after the plain unmount and queues a `ReapJob`. The
//! queue belongs to the reap worker of `crate::reaper`. Until a worker
//! has claimed it ([`Agent::claim_reaps`]), the connection thread that
//! answered a removal drains the queue after it has written the reply
//! ([`Agent::after_reply`]), one thread at a time: the caller never
//! waits for a reap, and no removal is left with its hold mounted.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use hr_api::control::{Step, WorktreeInfo};
use hr_api::event::{EventSink, JsonLinesSink, op};
use hr_api::snapfs::{SnapfsReply, SnapfsRequest};
use hr_api::{Config, Event};
use hr_common::clock::Clock;
use hr_common::{Counter, Counters, Epoch, Tier, WorktreeId, WorktreeState};
use hr_core::Oid;
use hr_fetch::Upstream;
use hr_track::judge::EpochBinding;
use hr_track::seen::SeenFile;
use hr_track::unvouched::{UnvouchedCache, UnvouchedNames};
use hr_worktree::lifecycle::{Attached, ReapJob, Reaped};
use hr_worktree::{Lifecycle, Record};

use crate::AgentError;
use crate::probe::{ProbeOutcome, ProbeReport, ProbeSteps};
use crate::snapfs::SnapfsApi;
use crate::socket::{SLOW_QUEUED, SLOW_RUNNING, SlowLane};

mod hook;
mod requests;
#[cfg(test)]
mod tests;

pub use requests::check;

/// The process name in the events the agent emits.
pub(crate) const PROCESS: &str = "hyperrepod";

/// How long a slow request waits for a permit of the slow lane before
/// it is refused as overloaded.
const SLOW_WAIT: Duration = Duration::from_secs(30);

/// The bound of a snapfs call that only reads state: `Hello`, `Stats`,
/// `Unpin`.
pub(crate) const SNAPFS_QUICK: Duration = Duration::from_secs(2);

/// Whether the agent accepts creates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierState {
    /// The probe found this tier.
    Ready(Tier),
    /// The probe could not finish: creates are refused with
    /// `unavailable`, and the agent probes again.
    Unavailable,
    /// No tier is supported: creates are refused with `unsupported`.
    Unsupported,
}

impl From<ProbeOutcome> for TierState {
    fn from(outcome: ProbeOutcome) -> TierState {
        match outcome {
            ProbeOutcome::Ready(tier) => TierState::Ready(tier),
            ProbeOutcome::Unavailable => TierState::Unavailable,
            ProbeOutcome::Unsupported => TierState::Unsupported,
        }
    }
}

/// The credentials of a control connection's peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    /// The peer's uid.
    pub uid: u32,
    /// The peer's gid.
    pub gid: u32,
    /// The peer's pid, for events.
    pub pid: u32,
}

/// What an agent is built from. Every field is a seam: tests pass a
/// `FakeUpstream`, a `FakeSnapfs`, a `ScriptedProbe`, a `ManualClock`, a
/// lifecycle over a `FakeMounter` and a `ScriptedGit`, and a memory
/// event sink.
pub struct AgentDeps {
    /// The configuration.
    pub config: Config,
    /// The lifecycle of the volume, with its own seams (mounter, git,
    /// tree store, clock). Its event sink should be wrapped with
    /// [`lifecycle_events`], so that a `worktree.create` event carries
    /// the agent's part of the creation.
    pub lifecycle: Lifecycle,
    /// The server, for resolve, ref watch and lease.
    pub upstream: Arc<dyn Upstream>,
    /// snapfs.
    pub snapfs: Arc<dyn SnapfsApi>,
    /// The system calls of the tier probe.
    pub probe: Arc<dyn ProbeSteps>,
    /// The clock: epoch bindings and event times.
    pub clock: Arc<dyn Clock>,
    /// The agent's counters.
    pub counters: Arc<Counters>,
    /// The agent's event sink.
    pub events: Arc<dyn EventSink>,
}

impl std::fmt::Debug for AgentDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentDeps").field("lifecycle", &self.lifecycle).finish_non_exhaustive()
    }
}

/// What the agent's part of a creation adds to the `worktree.create`
/// event the lifecycle emits on the same thread.
#[derive(Debug, Clone, Default)]
struct CreatePrefix {
    /// `snapshot` and `request`, in that order.
    steps: Vec<Step>,
    /// Network requests made for the creation.
    net_requests: u64,
}

thread_local! {
    /// The prefix of the creation this thread is running, if any.
    static CREATE_PREFIX: RefCell<Option<CreatePrefix>> = const { RefCell::new(None) };
    /// Events the lifecycle has emitted on this thread.
    static LIFECYCLE_EVENTS: Cell<u64> = const { Cell::new(0) };
}

/// The number of events the lifecycle has emitted on this thread so
/// far, through [`lifecycle_events`]. The dispatcher compares two
/// readings to know whether an operation reported itself.
pub(crate) fn lifecycle_events_emitted() -> u64 {
    LIFECYCLE_EVENTS.with(Cell::get)
}

/// Clears the creation prefix of this thread when the creation ends.
struct PrefixGuard;

impl PrefixGuard {
    fn set(prefix: CreatePrefix) -> PrefixGuard {
        CREATE_PREFIX.with(|slot| *slot.borrow_mut() = Some(prefix));
        PrefixGuard
    }
}

impl Drop for PrefixGuard {
    fn drop(&mut self) {
        CREATE_PREFIX.with(|slot| *slot.borrow_mut() = None);
    }
}

/// The sink a lifecycle of an agent emits to: see [`lifecycle_events`].
struct LifecycleEvents {
    inner: Arc<dyn EventSink>,
}

impl EventSink for LifecycleEvents {
    fn emit(&self, event: &Event) {
        LIFECYCLE_EVENTS.with(|count| count.set(count.get() + 1));
        let prefix = if event.op == op::WORKTREE_CREATE {
            CREATE_PREFIX.with(|slot| slot.borrow().clone())
        } else {
            None
        };
        let Some(prefix) = prefix else { return self.inner.emit(event) };
        let mut event = event.clone();
        let added: u64 = prefix.steps.iter().map(|step| step.dur_ns).sum();
        event.dur_ns = event.dur_ns.saturating_add(added);
        event.steps.splice(0..0, prefix.steps);
        if prefix.net_requests != 0 {
            event
                .counters
                .insert(Counter::CreateNetRequests.name().to_owned(), prefix.net_requests);
        }
        self.inner.emit(&event);
    }
}

/// Wrap the event sink of a lifecycle that an agent drives.
///
/// The lifecycle emits one `worktree.create` event per creation, with
/// its own steps (`branch` to `reply`). The agent's part comes before
/// them: step `request`, and step `snapshot` and the network requests at
/// a commit that was not live. A reader of the event log wants one line
/// per creation with every step
/// (`docs/design/02-crates-and-interfaces.md`, section 9), so this sink
/// puts the agent's part in front of the lifecycle's event. A creation
/// runs on the thread that asked for it, which is how the two meet.
///
/// The sink also counts what the lifecycle emits per thread, so that
/// the dispatcher adds its own `control.request` event exactly when an
/// operation ended before the lifecycle reported it. Over a lifecycle
/// whose sink is not wrapped, a request leaves two events instead of
/// one.
#[must_use]
pub fn lifecycle_events(inner: Arc<dyn EventSink>) -> Arc<dyn EventSink> {
    Arc::new(LifecycleEvents { inner })
}

/// The live commits the agent knows from memory.
#[derive(Debug, Default)]
struct LiveIndex {
    /// The current commit and root tree of each pinned ref, by full ref
    /// name. Written by the ref watch ([`Agent::set_pinned`]).
    pinned: BTreeMap<String, (Oid, Oid)>,
    /// Base and root tree of every record in state `live` or `parked`.
    bases: HashMap<Oid, Oid>,
    /// Base, root tree and count of the creates in flight.
    in_flight: HashMap<Oid, (Oid, u32)>,
    /// The generation of the rebuild that wrote `bases` last.
    generation: u64,
}

impl LiveIndex {
    /// The root tree of a commit that is live.
    fn root_of(&self, commit: &Oid) -> Option<Oid> {
        self.bases
            .get(commit)
            .copied()
            .or_else(|| self.in_flight.get(commit).map(|(root, _)| *root))
            .or_else(|| {
                self.pinned.values().find(|(pinned, _)| pinned == commit).map(|(_, root)| *root)
            })
    }

    /// Count one more create in flight at a commit.
    fn enter(&mut self, commit: Oid, root_tree: Oid) {
        self.in_flight.entry(commit).or_insert((root_tree, 0)).1 += 1;
    }

    /// A create in flight ended; `created` says whether a record now
    /// names the commit.
    fn leave(&mut self, commit: Oid, root_tree: Oid, created: bool) {
        if created {
            self.bases.insert(commit, root_tree);
        }
        if let Some(entry) = self.in_flight.get_mut(&commit) {
            entry.1 = entry.1.saturating_sub(1);
            if entry.1 == 0 {
                self.in_flight.remove(&commit);
            }
        }
    }
}

/// One worktree as the hook path needs it: its record as it was when
/// the cell was filled, its open seen set and the verdicts on its
/// unvouched roots. A cell is dropped whenever an operation of this
/// agent changes the record, and filled again by the next hook query.
#[derive(Debug)]
struct Track {
    record: Record,
    seen: SeenFile,
    verdicts: UnvouchedCache,
}

/// A worktree's mutex and what it guards.
type TrackCell = Arc<Mutex<Option<Track>>>;

/// What the agent last learnt about its neighbours.
#[derive(Debug, Clone, Copy, Default)]
struct Neighbours {
    /// Whether snapfs answered the last call.
    snapfs_up: bool,
    /// The session generation snapfs last reported.
    session: Option<u64>,
    /// Whether the server answered the last call.
    server_up: bool,
}

/// The agent.
pub struct Agent {
    deps: AgentDeps,
    tier: Mutex<TierState>,
    lane: SlowLane,
    slow_wait: Mutex<Duration>,
    index: Mutex<LiveIndex>,
    rebuilds: AtomicU64,
    tracks: Mutex<HashMap<WorktreeId, TrackCell>>,
    /// Worktrees whose index is being baked into a template.
    baking: Mutex<HashSet<WorktreeId>>,
    reaps: Mutex<VecDeque<ReapJob>>,
    reap_ready: Condvar,
    reaping: Mutex<()>,
    reap_worker: AtomicBool,
    probing: Mutex<()>,
    last_probe: Mutex<Option<ProbeReport>>,
    neighbours: Mutex<Neighbours>,
    shutdown: AtomicBool,
    /// Set by a detach that left nothing mounted, until a request or a
    /// recovery uses the volume again: see [`Agent::is_detached`].
    detached: AtomicBool,
    random: Mutex<u64>,
    unvouched: UnvouchedNames,
    event_log: OnceLock<Arc<JsonLinesSink>>,
    /// Why hook answers are refused on this node, when they are: the
    /// overlay attributes of an upper cannot be read.
    blind: Mutex<Option<String>>,
    /// The state of the background work: the mirror's single flight,
    /// the slots of stage B, the bake gate and the job queue.
    background: Background,
}

/// What the background modules keep in the agent: `crate::mirror`,
/// `crate::refs`, `crate::bake` and `crate::reaper`. None of it is
/// needed to answer a hook, and none of it is held across a subprocess
/// or a call that leaves the agent: each piece is a flag or a queue
/// under a mutex of its own, taken for an update only.
#[derive(Debug, Default)]
pub(crate) struct Background {
    /// One fetch or repack of the node mirror at a time.
    pub(crate) mirror: crate::mirror::State,
    /// The newest creatable commit of each pinned ref, for stage B.
    pub(crate) warm: crate::refs::Slots,
    /// One template bake at a time.
    pub(crate) bakes: crate::bake::Gate,
    /// The jobs of the background worker.
    pub(crate) jobs: crate::reaper::Jobs,
    /// Where a background thread waits out a back-off, so that a
    /// shutdown ends the wait.
    idle: Mutex<()>,
    idle_ended: Condvar,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("deps", &self.deps)
            .field("tier", &self.tier())
            .finish_non_exhaustive()
    }
}

/// A worktree marked for a template bake: see [`Agent::begin_bake`].
#[derive(Debug)]
pub struct Baking<'a> {
    agent: &'a Agent,
    id: WorktreeId,
}

impl Drop for Baking<'_> {
    fn drop(&mut self) {
        lock(&self.agent.baking).remove(&self.id);
    }
}

/// Lock a mutex; a panic of another thread does not stop the agent.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The time since `started`, in nanoseconds.
pub(crate) fn elapsed_ns(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

impl Agent {
    /// An agent over its dependencies. Does nothing yet: see
    /// [`Agent::recover`]. Creates are refused as unavailable until
    /// [`Agent::probe`] has run.
    #[must_use]
    pub fn new(deps: AgentDeps) -> Agent {
        // A seed from the system's random source, through the standard
        // library: epochs must differ, not be secret.
        let seed = std::collections::hash_map::RandomState::new().build_hasher().finish();
        let unvouched = UnvouchedNames::new(&deps.config.repo.unvouched_roots);
        Agent {
            deps,
            tier: Mutex::new(TierState::Unavailable),
            lane: SlowLane::new(SLOW_RUNNING, SLOW_QUEUED),
            slow_wait: Mutex::new(SLOW_WAIT),
            index: Mutex::new(LiveIndex::default()),
            rebuilds: AtomicU64::new(0),
            tracks: Mutex::new(HashMap::new()),
            baking: Mutex::new(HashSet::new()),
            reaps: Mutex::new(VecDeque::new()),
            reap_ready: Condvar::new(),
            reaping: Mutex::new(()),
            reap_worker: AtomicBool::new(false),
            probing: Mutex::new(()),
            last_probe: Mutex::new(None),
            neighbours: Mutex::new(Neighbours::default()),
            shutdown: AtomicBool::new(false),
            detached: AtomicBool::new(false),
            random: Mutex::new(seed),
            unvouched,
            event_log: OnceLock::new(),
            blind: Mutex::new(None),
            background: Background::default(),
        }
    }

    /// The state of the background work.
    pub(crate) fn background(&self) -> &Background {
        &self.background
    }

    /// Wait for `wait`, or until the agent shuts down. Returns whether
    /// the agent still runs. For the back-off of a background thread.
    pub(crate) fn pause(&self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        let mut idle = lock(&self.background.idle);
        loop {
            if self.is_shutting_down() {
                return false;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left == Duration::ZERO {
                return true;
            }
            idle = self
                .background
                .idle_ended
                .wait_timeout(idle, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Tell the agent which event log it writes, so that `hr stats`
    /// reports the events that log dropped as `events.dropped`.
    pub fn set_event_log(&self, log: Arc<JsonLinesSink>) {
        let _ = self.event_log.set(log);
    }

    /// The dependencies.
    #[must_use]
    pub fn deps(&self) -> &AgentDeps {
        &self.deps
    }

    /// Whether creates are accepted, and in which tier.
    #[must_use]
    pub fn tier(&self) -> TierState {
        *lock(&self.tier)
    }

    /// Run the tier probe with `floor`, the highest tier of the records
    /// on the volume, and keep its outcome. A tier that was found is
    /// never replaced: a later probe only matters while the state is not
    /// `Ready`. Returns the report, for `hr doctor`.
    pub fn probe(&self, floor: Option<Tier>) -> ProbeReport {
        let report = crate::probe::probe(self.deps.probe.as_ref(), floor);
        {
            let mut tier = lock(&self.tier);
            if !matches!(*tier, TierState::Ready(_)) {
                *tier = report.outcome.into();
            }
        }
        // What the session step learnt about snapfs: it answered, or
        // the step could not be tried.
        if let Some(session) =
            report.findings.iter().find(|finding| finding.check == crate::probe::check::SESSION)
        {
            let mut neighbours = lock(&self.neighbours);
            neighbours.snapfs_up = session.severity != hr_api::control::Severity::Failure;
            // The probe asks snapfs through its own seam: the session
            // generation its `Hello` named is taken from there, so that
            // `hr hello` reports it before any worktree's health was
            // asked for.
            if let Some(generation) = self.deps.probe.session_generation() {
                neighbours.session = Some(generation);
            }
        }
        *lock(&self.last_probe) = Some(report.clone());
        report
    }

    /// Probe again with a back-off for as long as the tier is not
    /// known and the agent runs: the body of the probe retry thread. A
    /// node whose snapfs was restarting when the agent started becomes
    /// creatable without an agent restart.
    pub fn probe_until_settled(&self) {
        let mut wait = Duration::from_millis(250);
        while self.tier() == TierState::Unavailable && !self.is_shutting_down() {
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_secs(30));
            self.probe_now();
        }
    }

    /// Probe with the floor of the volume's records, unless a probe is
    /// running: the probe's scratch directory is one.
    fn probe_now(&self) -> Option<ProbeReport> {
        let Ok(_only) = self.probing.try_lock() else { return None };
        Some(self.probe(self.floor()))
    }

    /// The tier for a create, or the typed refusal.
    pub fn create_tier(&self) -> Result<Tier, AgentError> {
        match self.tier() {
            TierState::Ready(tier) => Ok(tier),
            TierState::Unavailable => Err(AgentError::TierUnavailable),
            TierState::Unsupported => Err(AgentError::NoTier),
        }
    }

    /// The highest tier a record of the volume uses.
    fn floor(&self) -> Option<Tier> {
        let records = self.deps.lifecycle.list().unwrap_or_default();
        // Privileged is the higher tier: its number is the lower one.
        records.iter().map(|record| record.tier).min_by_key(|tier| *tier as u8)
    }

    /// Steps 2 to 7 of start: load, probe, resume reaps, delete
    /// condemned, attach, open seen sets. Idempotent: a second call finds
    /// everything mounted and nothing to reap.
    pub fn recover(&self) -> Result<(), AgentError> {
        let lifecycle = &self.deps.lifecycle;
        let loaded = lifecycle.load()?;
        self.set_detached(false);
        // A new load may be a new attach instance: no seen set opened
        // under an earlier one is kept.
        self.forget_all();
        let floor = loaded.records.iter().map(|record| record.tier).min_by_key(|tier| *tier as u8);
        self.probe(floor);
        self.check_attributes();

        // Removals that were answered are finished or rolled back before
        // anything is mounted. One that cannot end now (a hold that
        // stays busy) is tried again by the reap queue.
        for job in &loaded.reaps {
            if lifecycle.reap(job).is_err() {
                self.queue_reap(*job);
            }
        }
        lifecycle.delete_condemned()?;
        let attached = lifecycle.attach(None)?;
        self.rebuild_bases()?;

        // The seen set of every worktree that is mounted now. One that
        // cannot be opened stays closed: its hook queries fail, and git
        // scans.
        for outcome in &attached {
            if let Attached::Mounted(record) | Attached::AlreadyMounted(record) = outcome {
                let cell = self.cell(record.id);
                let mut guard = lock(&cell);
                if guard.is_none()
                    && let Ok(track) = self.open_track(record.clone())
                {
                    *guard = Some(track);
                }
            }
        }
        Ok(())
    }

    /// Whether the overlay attributes of a privileged upper can be read
    /// by this process. Without them a redirect or an opaque directory
    /// reads as an ordinary one, which would under-report: hook answers
    /// are refused instead, and git scans.
    fn check_attributes(&self) {
        let unreadable = self.deps.probe.attributes_readable(Tier::Privileged).err();
        *lock(&self.blind) = unreadable;
    }

    /// Why hook answers for a worktree of `tier` are refused on this
    /// node, if they are.
    fn blind_to(&self, tier: Tier) -> Option<String> {
        match tier {
            Tier::Privileged => lock(&self.blind).clone(),
            // `user.overlay.*` needs no privilege.
            Tier::Rootless => None,
        }
    }

    /// Whether [`Request::Shutdown`](hr_api::control::Request::Shutdown)
    /// was accepted: the socket stops accepting.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    /// Stop accepting requests. Live worktrees stay mounted.
    pub fn shut_down(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Each waiter checks the flag under its own mutex: taking the
        // mutex here means no waiter is between its check and its wait.
        drop(lock(&self.reaps));
        self.reap_ready.notify_all();
        drop(lock(&self.background.idle));
        self.background.idle_ended.notify_all();
        self.background.warm.wake();
        self.background.jobs.wake();
        self.background.mirror.wake();
    }

    /// Whether the volume was detached and nothing has used it since.
    ///
    /// `hr detach` promises that nothing of hyperrepo is mounted from
    /// the volume when it returns without a busy worktree: whoever asked
    /// may unmount the volume next. The background work keeps that
    /// promise by doing nothing on its own that mounts or deletes there
    /// while this holds: no template is baked and no condemned worktree
    /// is deleted. A create, an attach or a recovery ends it: each is a
    /// caller's decision to use the volume again.
    #[must_use]
    pub fn is_detached(&self) -> bool {
        self.detached.load(Ordering::SeqCst)
    }

    /// Remember whether the volume is detached.
    pub(crate) fn set_detached(&self, detached: bool) {
        self.detached.store(detached, Ordering::SeqCst);
    }

    /// Set the current commit of a pinned ref: the last step of stage A
    /// of the ref watch (`crate::refs`), after `EnsureSnapshot` and the
    /// refresh of the tree store handle. From now on a create at this
    /// ref or commit takes the short path.
    pub fn set_pinned(&self, name: &str, commit: Oid, root_tree: Oid) {
        lock(&self.index).pinned.insert(name.to_owned(), (commit, root_tree));
    }

    /// Forget a pinned ref that was deleted upstream.
    pub fn clear_pinned(&self, name: &str) {
        lock(&self.index).pinned.remove(name);
    }

    /// The pinned refs and their current commits, by name: the pinned
    /// live commits of a collection.
    #[must_use]
    pub fn pinned(&self) -> Vec<(String, Oid, Oid)> {
        lock(&self.index)
            .pinned
            .iter()
            .map(|(name, (commit, root))| (name.clone(), *commit, *root))
            .collect()
    }

    /// The bases of the creates in flight: live commits no record names
    /// yet. A collection reads this before it reads the records, so that
    /// a create that ends in between is in one of the two.
    #[must_use]
    pub fn creates_in_flight(&self) -> Vec<Oid> {
        lock(&self.index).in_flight.keys().copied().collect()
    }

    /// The root tree of a commit that is live by the agent's own state:
    /// a pinned ref, a record or a create in flight names it. `None`
    /// for any other commit, also one the node happens to hold.
    #[must_use]
    pub fn live_root(&self, commit: &Oid) -> Option<Oid> {
        lock(&self.index).root_of(commit)
    }

    /// Mark a worktree as the one a template is being baked in
    /// (`crate::bake`), until the result is dropped.
    ///
    /// A template is delivered to other worktrees with the token it was
    /// baked with, and only the worktree id in it is patched. That token
    /// must therefore be the creation token, which stands for whatever
    /// the receiving worktree's record says. While a worktree is marked,
    /// a hook query for it that carries its creation token is answered
    /// with that same token and no path, so the index git writes during
    /// the bake keeps it. That answer is true by construction: the
    /// baker made the worktree, holds it, and nothing else has written
    /// to it. Any other token gets no answer, and the bake fails.
    #[must_use]
    pub fn begin_bake(&self, id: WorktreeId) -> Baking<'_> {
        lock(&self.baking).insert(id);
        Baking { agent: self, id }
    }

    /// Rebuild the map of record bases from the records. Called after
    /// every operation that changes the state of a record. Generations
    /// order concurrent rebuilds: the one that started last wins, and it
    /// listed the records after every state change that had ended when
    /// it started.
    pub(crate) fn rebuild_bases(&self) -> Result<(), AgentError> {
        let generation = self.rebuilds.fetch_add(1, Ordering::SeqCst) + 1;
        let records = self.deps.lifecycle.list()?;
        let bases: HashMap<Oid, Oid> = records
            .iter()
            .filter(|record| matches!(record.state, WorktreeState::Live | WorktreeState::Parked))
            .map(|record| (record.base, record.root_tree))
            .collect();
        let mut index = lock(&self.index);
        if index.generation < generation {
            index.generation = generation;
            index.bases = bases;
        }
        Ok(())
    }

    /// The cell of a worktree, made when absent.
    fn cell(&self, id: WorktreeId) -> TrackCell {
        Arc::clone(lock(&self.tracks).entry(id).or_default())
    }

    /// Empty the cell of a worktree whose record changed: the next hook
    /// query reads the record and opens the seen set again. The cell
    /// itself stays, so that a worktree never has two open seen sets: a
    /// query that is in its walk ends first, and its next round finds
    /// the cell empty and fails, which is safe.
    pub(crate) fn forget(&self, id: WorktreeId) {
        let cell = lock(&self.tracks).get(&id).cloned();
        if let Some(cell) = cell {
            *lock(&cell) = None;
        }
    }

    /// Empty every cell: the volume was loaded again or detached.
    fn forget_all(&self) {
        let cells: Vec<TrackCell> = lock(&self.tracks).values().cloned().collect();
        for cell in cells {
            *lock(&cell) = None;
        }
    }

    /// Empty and drop the cell of a worktree that no longer exists.
    fn drop_cell(&self, id: WorktreeId) {
        self.forget(id);
        lock(&self.tracks).remove(&id);
    }

    /// A fresh epoch: random, and neither of the two reserved values.
    fn fresh_epoch(&self) -> Epoch {
        let mut state = lock(&self.random);
        loop {
            // splitmix64.
            *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = *state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            let epoch = Epoch(z ^ (z >> 31));
            if epoch.is_issuable() {
                return epoch;
            }
        }
    }

    /// The epoch binding for now, with a few more tries than one: a
    /// loaded machine can fail to give a steady reading for a moment.
    fn binding_now(&self) -> Result<EpochBinding, hr_track::judge::EpochEnd> {
        let attach = self.deps.lifecycle.attach_instance();
        let mut reading = EpochBinding::now(&*self.deps.clock, attach);
        for _ in 1..hook::CLOCK_TRIES {
            if reading.is_ok() {
                break;
            }
            reading = EpochBinding::now(&*self.deps.clock, attach);
        }
        reading
    }

    /// Open the seen set of a worktree, ending its epoch when the rules
    /// of `hr_track::seen` say so.
    fn open_track(&self, record: Record) -> Result<Track, AgentError> {
        let now = self.binding_now().map_err(hr_worktree::WorktreeError::from)?;
        let path = self.deps.lifecycle.volume().seen(record.id);
        let (seen, _) = SeenFile::open(&path, record.id, now, self.fresh_epoch())?;
        Ok(Track { record, seen, verdicts: UnvouchedCache::new() })
    }

    /// A record as `hr list` shows it.
    fn info(&self, record: &Record) -> WorktreeInfo {
        WorktreeInfo {
            id: record.id,
            name: record.name.clone(),
            state: record.state,
            slot: record.slot,
            path: record.slot.map(|slot| self.deps.lifecycle.slot_path(slot)),
            base: record.base,
            view: record.view,
            tier: record.tier,
            created_unix_ms: record.created_unix_ms,
        }
    }

    /// Call snapfs and remember whether it answered.
    pub(crate) fn snapfs(
        &self,
        request: &SnapfsRequest,
        timeout: Duration,
    ) -> Result<SnapfsReply, AgentError> {
        let reply = self.deps.snapfs.call(request, timeout);
        let mut neighbours = lock(&self.neighbours);
        match &reply {
            Ok(SnapfsReply::Hello { session, .. }) => {
                neighbours.snapfs_up = true;
                neighbours.session = Some(*session);
            }
            Ok(_) => neighbours.snapfs_up = true,
            // An error frame is an answer: snapfs is up and refused.
            Err(hr_api::ClientError::Frame(hr_common::frame::FrameError::Remote(_))) => {
                neighbours.snapfs_up = true;
            }
            Err(_) => neighbours.snapfs_up = false,
        }
        drop(neighbours);
        Ok(reply?)
    }

    /// Remember whether the server answered a call. The ref watch and
    /// the lease renewal report here too.
    pub fn note_server(&self, up: bool) {
        lock(&self.neighbours).server_up = up;
    }

    /// Put the second half of a removal in the reap queue.
    pub fn queue_reap(&self, job: ReapJob) {
        lock(&self.reaps).push_back(job);
        self.reap_ready.notify_one();
    }

    /// The reap worker takes the queue: from now on connection threads
    /// leave it alone ([`Agent::after_reply`]).
    pub fn claim_reaps(&self) {
        self.reap_worker.store(true, Ordering::SeqCst);
    }

    /// The next job of the reap queue, waiting up to `wait` for one.
    /// `None` at the bound and when the agent is shutting down with an
    /// empty queue. For the reap worker.
    pub fn next_reap(&self, wait: Duration) -> Option<ReapJob> {
        let deadline = Instant::now() + wait;
        let mut queue = lock(&self.reaps);
        loop {
            if let Some(job) = queue.pop_front() {
                return Some(job);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left == Duration::ZERO || self.is_shutting_down() {
                return None;
            }
            queue =
                self.reap_ready.wait_timeout(queue, left).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Finish one removal and keep the agent's memory in step with what
    /// became of the record: deleted, parked, rolled back or condemned.
    /// The reap worker calls this, not `Lifecycle::reap`.
    pub fn finish_reap(&self, job: &ReapJob) -> Result<Reaped, AgentError> {
        let reaped = self.deps.lifecycle.reap(job)?;
        match reaped {
            Reaped::Deleted => self.drop_cell(job.id),
            Reaped::Parked | Reaped::RolledBack | Reaped::Condemned => self.forget(job.id),
        }
        self.rebuild_bases()?;
        Ok(reaped)
    }

    /// Run every queued reap on the calling thread, then delete the
    /// condemned worktrees whose overlays are gone. One thread at a
    /// time; a second caller returns at once. A reap that fails goes
    /// back to the queue for the next call.
    pub fn drain_reaps(&self) {
        let Ok(_only) = self.reaping.try_lock() else { return };
        let mut failed = Vec::new();
        loop {
            let job = lock(&self.reaps).pop_front();
            let Some(job) = job else { break };
            if self.finish_reap(&job).is_err() {
                failed.push(job);
            }
        }
        // The lifecycle reported each failure in its `worktree.reap`
        // event.
        lock(&self.reaps).extend(failed);
        let _ = self.deps.lifecycle.delete_condemned();
    }

    /// Jobs waiting in the reap queue.
    #[must_use]
    pub fn reaps_queued(&self) -> usize {
        lock(&self.reaps).len()
    }

    /// What a connection thread does after it has written a reply: while
    /// no reap worker has claimed the queue, finish the removals that
    /// were answered.
    pub fn after_reply(&self) {
        if !self.reap_worker.load(Ordering::SeqCst) && self.reaps_queued() != 0 {
            self.drain_reaps();
        }
    }

    /// Count a create in flight at a commit, as a create does between
    /// its decision and its record. For tests of the live set.
    #[cfg(test)]
    pub(crate) fn enter_create(&self, commit: Oid, root_tree: Oid) {
        lock(&self.index).enter(commit, root_tree);
    }

    /// The bound a slow request waits for a permit. For tests.
    #[cfg(test)]
    pub(crate) fn set_slow_wait(&self, wait: Duration) {
        *lock(&self.slow_wait) = wait;
    }

    /// The slow lane.
    #[cfg(test)]
    pub(crate) fn lane(&self) -> &SlowLane {
        &self.lane
    }

    /// Emit the event of a request that has no operation of its own, or
    /// that ended before its operation began.
    fn emit_request(
        &self,
        name: &str,
        peer: Peer,
        started: Instant,
        worktree: Option<WorktreeId>,
        error: Option<&AgentError>,
    ) {
        let mut event = Event::ok(
            PROCESS,
            op::CONTROL_REQUEST,
            self.deps.clock.realtime_ns(),
            elapsed_ns(started),
        );
        event.worktree = worktree.map(|id| id.to_string());
        event.fields.insert("request".to_owned(), name.into());
        event.fields.insert("uid".to_owned(), peer.uid.into());
        event.fields.insert("pid".to_owned(), peer.pid.into());
        let event = match error {
            Some(error) => event.failed(error),
            None => event,
        };
        self.deps.events.emit(&event);
    }

    /// The node mirror.
    pub(crate) fn mirror(&self) -> PathBuf {
        self.deps.config.node_layout().mirror()
    }
}

/// The number of files in `dir` whose name ends in `.extension`; 0 for
/// a directory that cannot be listed.
pub(crate) fn count_files(dir: &Path, extension: &str) -> u64 {
    std::fs::read_dir(dir).map_or(0, |entries| {
        let named = entries
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|found| found == extension));
        u64::try_from(named.count()).unwrap_or(u64::MAX)
    })
}

/// An agent over fakes only: what the tests of this crate start from.
#[cfg(test)]
pub(crate) mod testing {
    use std::path::PathBuf;

    use hr_api::event::MemorySink;
    use hr_common::ManualClock;
    use hr_core::{Mode, TreeEntryRef};
    use hr_fetch::FakeUpstream;
    use hr_store::{BlobStore, RecordBuilder, TreeStore, TreeView};
    use hr_worktree::git::{GitCall, GitError, GitOutput, GitRunner, ScriptedGit};
    use hr_worktree::lifecycle::Deps;
    use hr_worktree::mount::FakeMounter;

    use super::*;
    use crate::probe::ScriptedProbe;
    use crate::snapfs::FakeSnapfs;

    /// What a test runs when the agent starts git.
    type OnCall = Arc<dyn Fn(&[&str]) + Send + Sync>;

    /// What a test answers a git call with, by its arguments: `None`
    /// leaves the call to the script.
    type Rule = Arc<dyn Fn(&[&str]) -> Option<GitOutput> + Send + Sync>;

    /// A scripted git that tells the test about each call while the call
    /// is "running": what the agent holds then is what it would hold
    /// across a real subprocess. A test of the node mirror turns it into
    /// stock git ([`TestGit::use_stock_git`]).
    #[derive(Default)]
    pub(crate) struct TestGit {
        pub(crate) script: ScriptedGit,
        on_call: Mutex<Option<OnCall>>,
        rules: Mutex<Vec<Rule>>,
        stock: Mutex<Option<hr_worktree::git::SystemGit>>,
        /// Every call, in order, however it was answered. The script's
        /// own log holds only the calls the script answered.
        log: Mutex<Vec<Vec<String>>>,
    }

    impl TestGit {
        /// Run `action` inside every git call from now on.
        pub(crate) fn on_call(&self, action: impl Fn(&[&str]) + Send + Sync + 'static) {
            *lock(&self.on_call) = Some(Arc::new(action));
        }

        /// Answer by rule from now on: a call for which `rule` returns
        /// an output gets it, whatever the script holds. Calls are
        /// recorded all the same.
        pub(crate) fn rule(
            &self,
            rule: impl Fn(&[&str]) -> Option<GitOutput> + Send + Sync + 'static,
        ) {
            lock(&self.rules).push(Arc::new(rule));
        }

        /// Fail every call whose arguments contain `word` from now on,
        /// with exit code 128 and `stderr`.
        pub(crate) fn fail(&self, word: &'static str, stderr: &'static str) {
            self.rule(move |args| {
                args.contains(&word).then(|| GitOutput {
                    code: Some(128),
                    stdout: Vec::new(),
                    stderr: stderr.as_bytes().to_vec(),
                })
            });
        }

        /// Forget every rule.
        pub(crate) fn clear_rules(&self) {
            lock(&self.rules).clear();
        }

        /// Run stock git from now on: the hermetic runner of the
        /// product. Calls are still recorded.
        pub(crate) fn use_stock_git(&self) {
            let program = std::env::var_os("HR_GIT").unwrap_or_else(|| "git".into());
            *lock(&self.stock) =
                Some(hr_worktree::git::SystemGit::new(std::path::Path::new(&program)));
        }

        /// The calls whose arguments contain `word`, in order.
        pub(crate) fn calls_of(&self, word: &str) -> Vec<Vec<String>> {
            lock(&self.log)
                .iter()
                .filter(|args| args.iter().any(|arg| arg == word))
                .cloned()
                .collect()
        }
    }

    impl GitRunner for TestGit {
        fn run(&self, call: &GitCall<'_>) -> Result<GitOutput, GitError> {
            let action = lock(&self.on_call).clone();
            if let Some(action) = action {
                action(call.args);
            }
            lock(&self.log).push(call.args.iter().map(|arg| (*arg).to_owned()).collect());
            let rules = lock(&self.rules).clone();
            let ruled = rules.iter().find_map(|rule| rule(call.args));
            let stock = lock(&self.stock).clone();
            match (ruled, stock) {
                (Some(output), _) => Ok(output),
                (None, Some(stock)) => stock.run(call),
                (None, None) => self.script.run(call),
            }
        }
    }

    /// The fakes behind a test agent, for scripting and for asserting on
    /// what the agent asked of them.
    pub(crate) struct Fakes {
        pub(crate) dir: PathBuf,
        pub(crate) config: Config,
        pub(crate) snapfs: Arc<FakeSnapfs>,
        pub(crate) probe: Arc<ScriptedProbe>,
        pub(crate) upstream: Arc<FakeUpstream>,
        pub(crate) events: Arc<MemorySink>,
        pub(crate) git: Arc<TestGit>,
        pub(crate) mounter: Arc<FakeMounter>,
        pub(crate) clock: Arc<ManualClock>,
        pub(crate) counters: Arc<Counters>,
        /// The agent's read-only handle of the node's tree store.
        pub(crate) trees: Arc<TreeStore>,
    }

    impl Fakes {
        /// Remove the temporary directory.
        pub(crate) fn clean(&self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }

        /// Another agent over the same volume, the same mount table and
        /// the same git: what a restart of the process is.
        pub(crate) fn restart(&self) -> Agent {
            Agent::new(self.deps())
        }

        fn deps(&self) -> AgentDeps {
            let lifecycle = Lifecycle::new(Deps {
                config: self.config.clone(),
                mounter: self.mounter.clone(),
                git: self.git.clone(),
                trees: self.trees.clone(),
                clock: self.clock.clone(),
                counters: Arc::clone(&self.counters),
                events: lifecycle_events(self.events.clone()),
            });
            AgentDeps {
                config: self.config.clone(),
                lifecycle,
                upstream: self.upstream.clone(),
                snapfs: self.snapfs.clone(),
                probe: self.probe.clone(),
                clock: self.clock.clone(),
                counters: Arc::clone(&self.counters),
                events: self.events.clone(),
            }
        }

        /// Commit a small tree to the node's tree store, as snapfs does
        /// through its own writer handle, and return its root. The
        /// agent's handle sees it after a refresh.
        pub(crate) fn commit_trees(&self, salt: u8) -> Oid {
            let writer = TreeStore::open(&self.config.node_layout().trees()).unwrap();
            let mut batch = writer.batch().unwrap();
            let mut put = |entries: &[(&str, Mode, Oid, u64)]| {
                let refs = || {
                    entries.iter().map(|(name, mode, oid, size)| {
                        TreeEntryRef::new(name.as_bytes(), *mode, *oid, *size, None).unwrap()
                    })
                };
                let mut builder = RecordBuilder::new();
                for entry in refs() {
                    builder.push(&entry).unwrap();
                }
                let bytes = builder.finish(&Oid::ZERO).unwrap().to_vec();
                let oid = TreeView::parse(&bytes).unwrap().git_tree_oid().unwrap();
                batch.add_entries(&oid, refs()).unwrap();
                oid
            };
            let blob = |byte: u8| Oid::from_bytes([byte; 20]);
            let deep = put(&[("y", Mode::Regular, blob(salt), 2)]);
            let src = put(&[("deep", Mode::Tree, deep, 0), ("x.txt", Mode::Regular, blob(2), 7)]);
            let root =
                put(&[("README.md", Mode::Regular, blob(1), 5), ("src", Mode::Tree, src, 0)]);
            batch.commit().unwrap();
            root
        }
    }

    /// An agent whose every seam is a fake, over empty stores in a fresh
    /// temporary directory, which the caller removes.
    pub(crate) fn agent(name: &str) -> (Agent, Fakes) {
        agent_with(name, |_| {})
    }

    /// [`agent`] with a configuration the test changes first.
    pub(crate) fn agent_with(name: &str, configure: impl FnOnce(&mut Config)) -> (Agent, Fakes) {
        let dir = std::env::temp_dir().join(format!("hyperrepod-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The temporary directory may be behind a symlink.
        let dir = dir.canonicalize().unwrap();
        let mut config = Config::default();
        config.node.state_dir = dir.join("node");
        config.node.run_dir = dir.join("run");
        config.node.slot_root = dir.join("wt");
        config.node.bin_dir = dir.join("bin");
        config.volume.path = dir.join("volume");
        configure(&mut config);
        let server_trees = Arc::new(TreeStore::open(&dir.join("server/trees")).unwrap());
        let server_blobs = Arc::new(BlobStore::open(&dir.join("server/blobs")).unwrap());
        let upstream = Arc::new(FakeUpstream::new(server_trees, server_blobs));
        // The node store's writer is snapfs; the agent reads beside it.
        drop(TreeStore::open(&config.node_layout().trees()).unwrap());
        // A node mirror, as far as scripted git needs one: the agent
        // asks git about a mirror that exists and fetches one that does
        // not.
        let mirror = config.node_layout().mirror();
        std::fs::create_dir_all(&mirror).unwrap();
        std::fs::write(mirror.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let trees = Arc::new(TreeStore::open_read_only(&config.node_layout().trees()).unwrap());
        let fakes = Fakes {
            dir,
            config,
            snapfs: Arc::new(FakeSnapfs::new()),
            probe: Arc::new(ScriptedProbe::new()),
            upstream,
            events: Arc::new(MemorySink::default()),
            git: Arc::new(TestGit::default()),
            mounter: Arc::new(FakeMounter::new()),
            clock: Arc::new(ManualClock::new(1_700_000_000_000_000_000, 60_000_000_000)),
            counters: Arc::new(Counters::new()),
            trees,
        };
        (Agent::new(fakes.deps()), fakes)
    }

    /// A commit id of one repeated byte.
    pub(crate) fn commit(byte: u8) -> Oid {
        Oid::from_bytes([byte; 20])
    }

    /// An agent that has recovered an empty volume and found its tier,
    /// over a node store that holds one small tree, whose root is
    /// returned. No ref is pinned.
    pub(crate) fn recovered(
        name: &str,
        configure: impl FnOnce(&mut Config),
    ) -> (Agent, Fakes, Oid) {
        let (agent, fakes) = agent_with(name, configure);
        agent.recover().unwrap();
        assert_eq!(agent.tier(), TierState::Ready(Tier::Privileged));
        let root_tree = fakes.commit_trees(4);
        fakes.trees.refresh().unwrap();
        (agent, fakes, root_tree)
    }

    /// Shuts the agent down when dropped: a test that runs a worker on
    /// a scoped thread holds one, so that an assertion that fails ends
    /// the worker instead of waiting for it for ever.
    pub(crate) struct StopAtEnd<'a>(pub(crate) &'a Agent);

    impl Drop for StopAtEnd<'_> {
        fn drop(&mut self) {
            self.0.shut_down();
        }
    }

    /// One of git's variable-length integers (`encode_varint` in git's
    /// `varint.c`).
    fn git_varint(mut value: usize) -> Vec<u8> {
        let low = |value: usize| u8::try_from(value & 127).unwrap();
        let mut bytes = vec![low(value)];
        loop {
            value >>= 7;
            if value == 0 {
                break;
            }
            value -= 1;
            bytes.insert(0, 128 | low(value));
        }
        bytes
    }

    /// What stock `git status` does to the index of a new worktree, as
    /// far as a template needs it: every index of the volume that has
    /// no untracked cache gets one, with the worktree's slot path in its
    /// identity.
    pub(crate) fn add_untracked_caches(volume: &std::path::Path) {
        let volume = hr_common::VolumeLayout::of_volume(volume);
        let Ok(worktrees) = std::fs::read_dir(volume.worktrees()) else { return };
        for entry in worktrees.flatten() {
            let Some(id) =
                entry.file_name().to_str().and_then(|name| name.parse::<WorktreeId>().ok())
            else {
                continue;
            };
            let gitdir = volume.gitdir(id);
            let index_path = hr_worktree::gitdir::index_path(&gitdir);
            let (Ok(mut index), Ok(dot_git)) =
                (std::fs::read(&index_path), std::fs::read_to_string(gitdir.join("gitdir")))
            else {
                continue;
            };
            if index.windows(4).any(|window| window == b"UNTR") {
                continue;
            }
            let slot = dot_git.trim_end().trim_end_matches("/.git");
            let ident = format!("Location {slot}, system Test\0");
            let mut data = git_varint(ident.len());
            data.extend_from_slice(ident.as_bytes());
            let mut extension = b"UNTR".to_vec();
            extension.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
            extension.extend_from_slice(&data);
            // Before the trailer: 20 zero bytes, the skipped hash.
            let at = index.len() - 20;
            index.splice(at..at, extension);
            std::fs::write(&index_path, index).unwrap();
        }
    }

    impl Fakes {
        /// Let scripted git stand in for the status of a bake: scripted
        /// git writes nothing, so every `git status` adds the untracked
        /// cache where stock git would.
        pub(crate) fn bake_with_scripted_git(&self) {
            let volume = self.config.volume.path.clone();
            self.git.on_call(move |args| {
                if args.contains(&"status") {
                    add_untracked_caches(&volume);
                }
            });
        }

        /// A plain directory where snapfs would serve the commit in the
        /// repository owner's view: what a pre-warm walks.
        pub(crate) fn serve_snapshot(&self, commit: Oid) -> PathBuf {
            let repo = &self.config.repo;
            let view = hr_common::View::current(hr_core::Owner {
                uid: repo.owner_uid,
                gid: repo.owner_gid,
            });
            let dir = self.config.run_layout().snapshot(&hr_common::SnapshotId { view, commit });
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("README.md"), b"hello").unwrap();
            std::fs::write(dir.join("src/x.txt"), b"content").unwrap();
            dir
        }
    }
}
