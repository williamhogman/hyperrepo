//! The ref watch and the pinned-ref policy.
//!
//! One `WatchRefs` stream per node (architecture, sections 5.5 and 9.2).
//! A ref event is handled in two stages, on two threads, because the two
//! halves have different budgets: a commit must be creatable seconds
//! after its push (B-INGEST: p50 2 s), and warming it takes longer than
//! that by itself (B-PREWARM: p50 4 s, and a template bake after it).
//!
//! ## Stage A: creatable. Per event, in order, on the watch thread
//!
//! 1. Fetch the node mirror (history first: create waits for it). One
//!    fetch brings every ref that moved; events that arrive while it
//!    runs share the next one.
//! 2. Ask snapfs for the snapshot (`EnsureSnapshot`: the tree delta, and
//!    a pin).
//! 3. Refresh the tree store handle; advance
//!    `refs/remotes/origin/<ref>` in the common dir with stock
//!    `git update-ref`; put the commit in the live-commit map as the
//!    ref's current commit; release the pin. The map comes last: a
//!    replayed event whose commit is the pinned one counts as handled,
//!    so nothing may be pinned whose stage A did not end.
//! 4. Store the event's cursor and hand the commit to stage B.
//!
//! After step 3 `hr create --base <ref>` uses the new commit: without a
//! template (the native index, 11 to 14 ms more) and with blobs arriving
//! on first read. Stage A carries B-INGEST.
//!
//! A step that fails stops the sequence for that event and is retried
//! with the next event or after a back-off; the cursor is stored only
//! after step 3, so a restart replays what was not finished.
//!
//! ## Stage B: warm. Coalesced, on its own thread
//!
//! Stage B keeps one slot per pinned ref: the newest commit stage A
//! handed over. A commit that is replaced before its turn is skipped, so
//! a burst of pushes costs one warm-up, not one each.
//!
//! 1. Ask snapfs for the blobs (`PrefetchBlobs`).
//! 2. Pre-warm the commit directory ([`crate::prewarm`]).
//! 3. Bake the index template ([`crate::bake`]).
//!
//! Stage B carries B-PREWARM. Live reads and creates always go first:
//! prefetch uses the fetch streams misses leave free.
//!
//! ## Where refs live
//!
//! `refs/remotes/origin/*` are in the common dir of the volume, where
//! every worktree sees them, never in the node mirror (which worktrees
//! reach only as an object alternate). They are written by stock
//! `git update-ref` here and by nothing else of hyperrepo
//! (`hr_worktree::gitdir::REMOTE`). The remote's refspec maps branches
//! only, so a pinned ref outside `refs/heads/` is made creatable and
//! warm and gets no remote-tracking ref.
//!
//! The cursor is the one piece of state here, kept in
//! `<node>/refs.cursor`: the decimal cursor and a newline, published by
//! rename. Losing it costs a replay, never correctness.
//!
//! ## What the watch does beside the events
//!
//! The pinned map is memory, so every start of the watch resolves the
//! pinned refs afresh and runs stage A for each: without that a node
//! whose refs did not move since its agent restarted would know no
//! pinned commit. A `reset` event does the same.
//!
//! A resolve says where a ref is now; the events replayed after it may
//! be older than that. Until the stream has caught up with what the
//! resolve said, an event of a ref is handled only when it continues
//! from the ref's pinned commit (its old commit is the pinned one). An
//! event that names the pinned commit as its new one is where the
//! stream caught up. So a replay never moves a ref backwards, and costs
//! no git process and no snapfs call per stale event.
//!
//! When the stream goes idle (a heartbeat) or ends, a ref whose
//! passed-over events did not lead to its pinned commit is resolved
//! again: a server that lost its log publishes a ref anew, as created,
//! and that event continues from nothing the node knows.
//!
//! The stored cursor moves with every event that was handled, and at a
//! heartbeat and at the end of a connection past the events that
//! needed nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use hr_api::Event;
use hr_api::control::Step;
use hr_api::event::op;
use hr_api::snapfs::{SnapfsReply, SnapfsRequest};
use hr_common::durable::{Durability, write_atomic};
use hr_common::{Counter, SnapshotId, View};
use hr_core::{Oid, Owner};
use hr_fetch::UpstreamError;
use hr_fetch::upstream::{Flow, IngestState, RefEvent, RefQuery};
use hr_worktree::WorktreeError;
use hr_worktree::git::{GitCall, NO_HOOK};

use crate::AgentError;
use crate::agent::{Agent, PROCESS, elapsed_ns, lock};

/// The pinned refs of a node and their current commits: the pinned live
/// commits of collection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pinned {
    /// Ref name, commit and root tree, one per pinned ref that resolved.
    pub refs: Vec<(String, Oid, Oid)>,
}

impl Pinned {
    /// The pinned refs the agent knows now.
    #[must_use]
    pub fn of(agent: &Agent) -> Pinned {
        Pinned { refs: agent.pinned() }
    }

    /// The commit of a pinned ref.
    #[must_use]
    pub fn commit_of(&self, name: &str) -> Option<Oid> {
        self.refs.iter().find(|(pinned, _, _)| pinned == name).map(|(_, commit, _)| *commit)
    }
}

/// What stage A hands to stage B: the newest creatable commit of a
/// pinned ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warm {
    /// The pinned ref.
    pub name: String,
    /// Its commit.
    pub commit: Oid,
    /// The commit's root tree.
    pub root_tree: Oid,
}

/// The slots of stage B: one per pinned ref, holding the newest commit
/// stage A handed over and when.
#[derive(Debug, Default)]
pub(crate) struct Slots {
    waiting: Mutex<BTreeMap<String, (Warm, Instant)>>,
    filled: Condvar,
}

impl Slots {
    /// Wake stage B: the agent shuts down.
    pub(crate) fn wake(&self) {
        drop(lock(&self.waiting));
        self.filled.notify_all();
    }
}

/// The names of the timed steps of the two stages, in order.
pub mod step {
    /// Stage A, step 1: the mirror holds the commit.
    pub const MIRROR: &str = "mirror";
    /// Stage A, step 2: the snapshot, and the refreshed tree store.
    pub const SNAPSHOT: &str = "snapshot";
    /// Stage A, step 3: the live-commit map and the remote-tracking ref.
    pub const REFS: &str = "refs";
    /// Stage B, step 1: the blobs.
    pub const BLOBS: &str = "blobs";
    /// Stage B, step 2: the walk.
    pub const PREWARM: &str = "prewarm";
    /// Stage B, step 3: the template.
    pub const TEMPLATE: &str = "template";
}

/// What a `PrefetchBlobs` call is given beyond snapfs's own bound of 30
/// minutes, so that the agent hears snapfs's answer and not its own
/// timeout.
const PREFETCH_TIMEOUT: Duration = Duration::from_secs(31 * 60);

/// The first and the longest back-off of a stage that failed.
const BACKOFF: (Duration, Duration) = (Duration::from_millis(250), Duration::from_secs(30));

/// The view pinned commits are made mountable, pre-warmed and baked in:
/// the repository owner's.
pub(crate) fn owner_view(agent: &Agent) -> View {
    let repo = &agent.deps().config.repo;
    View::current(Owner { uid: repo.owner_uid, gid: repo.owner_gid })
}

/// Timed steps of one stage.
struct Timed {
    last: Instant,
    steps: Vec<Step>,
}

impl Timed {
    fn start() -> Timed {
        Timed { last: Instant::now(), steps: Vec::new() }
    }

    fn end(&mut self, name: &str) {
        self.steps.push(Step { name: name.to_owned(), dur_ns: elapsed_ns(self.last) });
        self.last = Instant::now();
    }
}

/// What the `ref.event` event of one stage says beside its steps.
struct Report<'a> {
    /// `creatable` or `warm`.
    stage: &'static str,
    /// The ref.
    name: &'a str,
    /// The commit, `None` for a deletion.
    commit: Option<&'a Oid>,
    /// Stage A: milliseconds since the server finished the ingest.
    /// Stage B: milliseconds since stage A handed the commit over.
    since_ms: Option<u64>,
}

/// Emit the `ref.event` event of one stage.
fn emit(
    agent: &Agent,
    report: &Report<'_>,
    started: Instant,
    timed: Timed,
    error: Option<&AgentError>,
) {
    let deps = agent.deps();
    let mut event =
        Event::ok(PROCESS, op::REF_EVENT, deps.clock.realtime_ns(), elapsed_ns(started));
    event.commit = report.commit.map(Oid::to_string);
    event.steps = timed.steps;
    event.fields.insert("stage".to_owned(), report.stage.into());
    event.fields.insert("ref".to_owned(), report.name.into());
    if let Some(since) = report.since_ms {
        event.fields.insert("since_ms".to_owned(), since.into());
    }
    let event = match error {
        Some(error) => event.failed(error),
        None => event,
    };
    deps.events.emit(&event);
}

/// Advance `refs/remotes/origin/<branch>` in the common dir, with stock
/// git as the repository's owner. A ref outside `refs/heads/` has no
/// remote-tracking ref.
fn advance_remote_ref(agent: &Agent, name: &str, commit: &Oid) -> Result<(), AgentError> {
    let Some(branch) = name.strip_prefix("refs/heads/") else { return Ok(()) };
    let lifecycle = &agent.deps().lifecycle;
    let common = lifecycle.volume().common_dir();
    let target = format!("refs/remotes/{}/{branch}", hr_worktree::gitdir::REMOTE);
    let commit = commit.to_string();
    let mut args: Vec<&str> = NO_HOOK.to_vec();
    args.extend_from_slice(&["update-ref", "-m", "hyperrepo: ref watch", &target, &commit]);
    let call = GitCall { cwd: &common, args: &args, env: &[], run_as: lifecycle.git_user(None) };
    let output = lifecycle.deps().git.run(&call).map_err(WorktreeError::from)?;
    if output.success() {
        Ok(())
    } else {
        Err(AgentError::Worktree(WorktreeError::from(hr_worktree::git::GitError::Failed {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            code: output.code,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })))
    }
}

/// Stage A for one ref event: make the commit creatable. Returns what
/// stage B should warm, `None` for a heartbeat, a ref that is not pinned
/// or a deletion.
///
/// Steps 1 to 3 of the module documentation. The pin of step 2 is
/// released on every path, after the commit is in the live-commit map
/// or the stage failed. Emits one `ref.event` event with stage
/// `creatable`.
pub fn make_creatable(agent: &Agent, event: &RefEvent) -> Result<Option<Warm>, AgentError> {
    let Some(name) = &event.name else { return Ok(None) };
    if !agent.deps().config.repo.pinned_refs.contains(name) {
        return Ok(None);
    }
    let started = Instant::now();
    let mut timed = Timed::start();
    let result = creatable_steps(agent, name, event, &mut timed);
    let since_ingest = (event.ingested_unix_ms != 0)
        .then(|| (agent.deps().clock.realtime_ns() / 1_000_000).checked_sub(event.ingested_unix_ms))
        .flatten();
    let report = Report {
        stage: "creatable",
        name,
        commit: event.new_commit.as_ref(),
        since_ms: since_ingest,
    };
    emit(agent, &report, started, timed, result.as_ref().err());
    result
}

fn creatable_steps(
    agent: &Agent,
    name: &str,
    event: &RefEvent,
    timed: &mut Timed,
) -> Result<Option<Warm>, AgentError> {
    let Some(commit) = event.new_commit else {
        // Deleted upstream: the ref names no live commit any more. The
        // node keeps what it fetched, the remote-tracking ref included,
        // as a stock fetch without `--prune` does.
        agent.clear_pinned(name);
        return Ok(None);
    };
    let root_tree = event.root_tree.ok_or_else(|| {
        AgentError::Server(UpstreamError::Malformed(
            "a ref event with a commit and no root tree".to_owned(),
        ))
    })?;
    // Step 1: history. A create must find the commit in the mirror.
    let bound = Duration::from_millis(agent.deps().config.server.call_timeout_ms);
    crate::mirror::ensure_commit(agent, &commit, bound)?;
    timed.end(step::MIRROR);
    // Step 2: the snapshot, pinned, and the tree store handle refreshed.
    let ensured = agent.ensure(commit, root_tree, owner_view(agent))?;
    timed.end(step::SNAPSHOT);
    // Step 3: the remote-tracking ref, then live by the ref, both under
    // the pin. The ref is written first: the watch takes an event whose
    // commit is the pinned one as handled, so a commit that was pinned
    // before a write that failed would keep a stale remote-tracking ref
    // until the ref moved again, and the removal guard would call
    // pushed work unpushed for that long.
    let advanced = advance_remote_ref(agent, name, &commit);
    if advanced.is_ok() {
        agent.set_pinned(name, commit, root_tree);
    }
    drop(ensured);
    advanced?;
    timed.end(step::REFS);
    Ok(Some(Warm { name: name.to_owned(), commit, root_tree }))
}

/// Stage B for one commit: blobs, pre-warm, template. Emits one
/// `ref.event` event with stage `warm` and one `prewarm` event.
pub fn make_warm(agent: &Agent, warm: &Warm) -> Result<(), AgentError> {
    warm_one(agent, warm, None)
}

fn warm_one(agent: &Agent, warm: &Warm, handed_over: Option<Instant>) -> Result<(), AgentError> {
    let started = Instant::now();
    let mut timed = Timed::start();
    let result = warm_steps(agent, warm, &mut timed);
    let since_ms =
        handed_over.map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX));
    let report = Report { stage: "warm", name: &warm.name, commit: Some(&warm.commit), since_ms };
    emit(agent, &report, started, timed, result.as_ref().err());
    result
}

fn warm_steps(agent: &Agent, warm: &Warm, timed: &mut Timed) -> Result<(), AgentError> {
    let deps = agent.deps();
    // Step 1: every blob of the commit.
    let prefetch = SnapfsRequest::PrefetchBlobs { commit: warm.commit };
    match agent.snapfs(&prefetch, PREFETCH_TIMEOUT)? {
        SnapfsReply::Prefetched { .. } => {}
        other => {
            return Err(AgentError::Invalid(format!(
                "snapfs answered PrefetchBlobs with another reply: {other:?}"
            )));
        }
    }
    timed.end(step::BLOBS);
    // Step 2: the kernel caches of the commit directory.
    let snapshot = SnapshotId { view: owner_view(agent), commit: warm.commit };
    let dir = deps.config.run_layout().snapshot(&snapshot);
    let walk_started = Instant::now();
    let walked = crate::prewarm::prewarm(
        &dir,
        &deps.config.snapfs.prewarm_probe_names,
        deps.config.snapfs.threads,
    );
    let mut event =
        Event::ok(PROCESS, op::PREWARM, deps.clock.realtime_ns(), elapsed_ns(walk_started));
    event.commit = Some(warm.commit.to_string());
    match &walked {
        Ok(report) => {
            deps.counters.inc(Counter::PrewarmCount);
            event.counters.insert(Counter::PrewarmCount.name().to_owned(), 1);
            event.fields.insert("directories".to_owned(), report.directories.into());
            event.fields.insert("files".to_owned(), report.files.into());
            event.fields.insert("bytes".to_owned(), report.bytes.into());
            event.fields.insert("probes".to_owned(), report.probes.into());
            deps.events.emit(&event);
        }
        Err(error) => deps.events.emit(&event.failed(error)),
    }
    walked?;
    timed.end(step::PREWARM);
    // Step 3: the template, through the caches the walk filled.
    crate::bake::bake(agent, &snapshot, &warm.root_tree)?;
    timed.end(step::TEMPLATE);
    Ok(())
}

/// Hand a creatable commit to stage B. It replaces the commit that
/// waits for the same ref.
pub fn hand_over(agent: &Agent, warm: Warm) {
    let slots = &agent.background().warm;
    lock(&slots.waiting).insert(warm.name.clone(), (warm, Instant::now()));
    slots.filled.notify_all();
}

/// The commits that wait for stage B.
#[must_use]
pub fn waiting(agent: &Agent) -> Vec<Warm> {
    lock(&agent.background().warm.waiting).values().map(|(warm, _)| warm.clone()).collect()
}

/// Take the next waiting commit, waiting up to `wait` for one, and warm
/// it. `None` when none came. A commit whose warm-up failed goes back
/// to its slot unless a newer one took it.
pub fn warm_next(agent: &Agent, wait: Duration) -> Option<Result<Warm, AgentError>> {
    let slots = &agent.background().warm;
    let deadline = Instant::now() + wait;
    let (warm, handed_over) = {
        let mut waiting = lock(&slots.waiting);
        loop {
            if let Some((_, taken)) = waiting.pop_first() {
                break taken;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left == Duration::ZERO || agent.is_shutting_down() {
                return None;
            }
            waiting = slots
                .filled
                .wait_timeout(waiting, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    };
    Some(match warm_one(agent, &warm, Some(handed_over)) {
        Ok(()) => Ok(warm),
        Err(error) => {
            lock(&slots.waiting).entry(warm.name.clone()).or_insert((warm, handed_over));
            Err(error)
        }
    })
}

/// Run stage B until the agent shuts down. A warm-up that fails is
/// reported in its event and tried again after a back-off, unless a
/// newer commit of the ref has arrived by then.
pub fn warm(agent: &Agent) -> Result<(), AgentError> {
    let mut backoff = BACKOFF.0;
    while !agent.is_shutting_down() {
        match warm_next(agent, Duration::from_secs(1)) {
            None => {}
            Some(Ok(_)) => backoff = BACKOFF.0,
            Some(Err(_)) => {
                if !agent.pause(backoff) {
                    break;
                }
                backoff = (backoff * 2).min(BACKOFF.1);
            }
        }
    }
    Ok(())
}

/// Read the stored cursor: 0 when the file is absent or is not a
/// number, which costs a replay.
#[must_use]
pub fn stored_cursor(agent: &Agent) -> u64 {
    let path = agent.deps().config.node_layout().refs_cursor();
    std::fs::read_to_string(path).ok().and_then(|text| text.trim_end().parse().ok()).unwrap_or(0)
}

/// Store the cursor: by rename, not synced.
fn store_cursor(agent: &Agent, cursor: u64) -> Result<(), AgentError> {
    let path = agent.deps().config.node_layout().refs_cursor();
    write_atomic(&path, format!("{cursor}\n").as_bytes(), Durability::None)
        .map_err(|error| AgentError::Worktree(WorktreeError::from(error)))
}

/// Resolve the pinned refs on the server and run stage A for each that
/// is not at its resolved commit already. A ref the server does not
/// know, or refuses, is no longer pinned to anything; a ref whose
/// commit is not ingested yet fails the resolve, which is tried again.
/// Returns the first failure after every ref had its turn.
pub fn resolve_pinned(agent: &Agent) -> Result<(), AgentError> {
    let deps = agent.deps();
    let refs = deps.config.repo.pinned_refs.clone();
    if refs.is_empty() {
        return Ok(());
    }
    let resolution = deps.upstream.resolve(&RefQuery { refs, commits: Vec::new(), ingest: true });
    agent.note_server(!matches!(
        &resolution,
        Err(UpstreamError::Unavailable(_) | UpstreamError::Timeout(_))
    ));
    let resolution = resolution?;
    crate::mirror::note_url(agent, &resolution.server.mirror_url);
    let pinned = Pinned::of(agent);
    let mut first_failure = None;
    for item in resolution.items {
        let Some(name) = item.name else { continue };
        let event = |commit: Option<Oid>| RefEvent {
            cursor: 0,
            name: Some(name.clone()),
            old_commit: pinned.commit_of(&name),
            new_commit: commit,
            root_tree: item.root_tree,
            ingested_unix_ms: 0,
            reset: false,
        };
        let outcome = match (item.state, item.commit) {
            (IngestState::Ingested, Some(commit)) if pinned.commit_of(&name) == Some(commit) => {
                Ok(None)
            }
            (IngestState::Ingested, Some(commit)) => make_creatable(agent, &event(Some(commit))),
            (IngestState::Pending, Some(commit)) => {
                Err(AgentError::CommitPending(commit.to_string()))
            }
            // Nothing to mount: the ref is gone, or its commit cannot be
            // mounted lazily. Trying again would not change that.
            (IngestState::Unknown | IngestState::Refused, _) | (_, None) => {
                make_creatable(agent, &event(None))
            }
        };
        match outcome {
            Ok(Some(warm)) => hand_over(agent, warm),
            Ok(None) => {}
            Err(error) => {
                first_failure.get_or_insert(error);
            }
        }
    }
    first_failure.map_or(Ok(()), Err)
}

/// What one connection of the watch keeps between events.
struct Following {
    /// Refs whose events are known to continue from the pinned commit.
    caught_up: BTreeSet<String>,
    /// Refs with events that were passed over as older than the pinned
    /// commit, and the new commit of the last such event.
    behind: BTreeMap<String, Option<Oid>>,
    /// The cursor of the last event that was handled or needed nothing.
    cursor: u64,
    /// The cursor in the file.
    stored: u64,
}

impl Following {
    /// One event of the stream. An error ends the connection; the event
    /// is then replayed.
    fn on_event(&mut self, agent: &Agent, event: &RefEvent) -> Result<(), AgentError> {
        if event.reset {
            // Events were lost: where every ref is now is the server's
            // to say, and what follows may be older than that.
            resolve_pinned(agent)?;
            self.caught_up.clear();
            self.behind.clear();
        }
        let Some(name) = &event.name else {
            // A heartbeat: everything up to its cursor was delivered.
            self.settle(agent)?;
            self.cursor = self.cursor.max(event.cursor);
            return self.store(agent);
        };
        let pinned = Pinned::of(agent).commit_of(name);
        if event.new_commit.is_some() && event.new_commit == pinned {
            // The stream has reached what the node already has.
            self.caught_up.insert(name.clone());
            self.behind.remove(name);
        } else if pinned.is_none() || self.caught_up.contains(name) || event.old_commit == pinned {
            if let Some(warm) = make_creatable(agent, event)? {
                hand_over(agent, warm);
            }
            self.caught_up.insert(name.clone());
            self.behind.remove(name);
            self.cursor = self.cursor.max(event.cursor);
            return self.store(agent);
        } else {
            self.behind.insert(name.clone(), event.new_commit);
        }
        self.cursor = self.cursor.max(event.cursor);
        Ok(())
    }

    /// The stream is idle or over: every event up to here was seen. A
    /// ref whose passed-over events did not lead to its pinned commit
    /// is not where the server has it (the server published it anew
    /// after it lost its log, say): the server is asked.
    fn settle(&mut self, agent: &Agent) -> Result<(), AgentError> {
        let pinned = Pinned::of(agent);
        let astray = self.behind.iter().any(|(name, last)| *last != pinned.commit_of(name));
        self.behind.clear();
        if astray {
            self.caught_up.clear();
            resolve_pinned(agent)?;
        }
        Ok(())
    }

    fn store(&mut self, agent: &Agent) -> Result<(), AgentError> {
        if self.cursor != self.stored {
            store_cursor(agent, self.cursor)?;
            self.stored = self.cursor;
        }
        Ok(())
    }
}

/// One connection of the watch: from the stored cursor until the stream
/// fails, a stage fails or the agent shuts down.
pub fn watch_once(agent: &Agent) -> Result<(), AgentError> {
    let deps = agent.deps();
    let stored = stored_cursor(agent);
    let mut following =
        Following { caught_up: BTreeSet::new(), behind: BTreeMap::new(), cursor: stored, stored };
    let mut failure = None;
    let stream = deps.upstream.watch_refs(&deps.config.repo.pinned_refs, stored, &mut |event| {
        agent.note_server(true);
        if agent.is_shutting_down() {
            return Flow::Stop;
        }
        match following.on_event(agent, &event) {
            Ok(()) => Flow::Continue,
            Err(error) => {
                failure = Some(error);
                Flow::Stop
            }
        }
    });
    if let Some(error) = failure {
        // The event that failed is replayed: the cursor stays before it.
        return Err(error);
    }
    // The connection is over and every event it brought was seen: the
    // next one need not bring them again.
    following.settle(agent)?;
    following.store(agent)?;
    match stream {
        Ok(()) => Ok(()),
        Err(error) => {
            // A watch that was silent for the bound of a call is a
            // quiet stream, not a server that is down.
            agent.note_server(!matches!(error, UpstreamError::Unavailable(_)));
            Err(error.into())
        }
    }
}

/// Run the watch until the agent shuts down: reconnect with back-off,
/// resume from the stored cursor, resolve the pinned refs afresh at the
/// start and on a `reset` event, run stage A for each event and feed
/// stage B.
pub fn watch(agent: &Agent) -> Result<(), AgentError> {
    if agent.deps().config.repo.pinned_refs.is_empty() {
        // Nothing to watch: an empty pattern list matches no ref.
        while agent.pause(BACKOFF.1) {}
        return Ok(());
    }
    let mut backoff = BACKOFF.0;
    let mut resolved = false;
    while !agent.is_shutting_down() {
        let outcome = if resolved {
            watch_once(agent)
        } else {
            resolve_pinned(agent).map(|()| resolved = true)
        };
        match outcome {
            Ok(()) => backoff = BACKOFF.0,
            // A stream that timed out between two heartbeats is
            // connected again at once.
            Err(AgentError::Server(UpstreamError::Timeout(_))) if resolved => {
                backoff = BACKOFF.0;
            }
            Err(_) => {
                if !agent.pause(backoff) {
                    break;
                }
                backoff = (backoff * 2).min(BACKOFF.1);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
