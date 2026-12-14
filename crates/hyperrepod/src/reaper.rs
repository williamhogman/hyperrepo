//! Background work: nothing here is on a request path.
//!
//! Two workers, so that a removal never waits for a bake or a
//! collection:
//!
//! - **The reap worker** runs [`ReapJob`]s only: the second half of a
//!   removal (`Lifecycle::reap`): the late-work walk, the final unmount
//!   that pays the sync, the deletion. Its queue is in memory and is
//!   rebuilt at start from the records in state `removing`
//!   (`Lifecycle::load`), so a removal that was answered is always
//!   finished. A reap that fails is reported and tried again after a
//!   back-off. Between reaps the worker deletes the condemned worktrees
//!   whose overlays are gone (`Lifecycle::delete_condemned`), unless the
//!   volume is detached (`Agent::is_detached`).
//! - **The background worker** runs [`Job`]s and timers:
//!   - **Bake**: the template of a commit that was created without one.
//!   - **Lease**: every `lease.renew_secs`, one `Lease` call with every
//!     record base and pinned commit of the node.
//!   - **Collect**: when the store nears its cap, one `Collect` call to
//!     snapfs with the live commits, then a template prune. Milestone
//!     M4: hr-store has no operation yet that drops what a live set does
//!     not reach, and snapfs refuses the call until it has.
//!
//! Creation never waits for either (R-PERF-REMOVAL-IS-CONSTANT-TIME).
//!
//! ## The job queue
//!
//! In memory, and a job is in it once. A bake that is lost with the
//! agent costs nothing but the template: the next create at that commit
//! queues it again. The queue is bounded; a job that finds it full is
//! dropped, which for a bake means the same.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use hr_api::Event;
use hr_api::event::op;
use hr_api::snapfs::{LiveCommit, SnapfsReply, SnapfsRequest};
use hr_common::{Counter, SnapshotId, WorktreeId};
use hr_core::Oid;
use hr_fetch::UpstreamError;
use hr_worktree::lifecycle::{ReapJob, Reaped};

use crate::AgentError;
use crate::agent::{Agent, PROCESS, SNAPFS_QUICK, elapsed_ns, lock};

/// One unit of work of the background worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// Bake a template.
    Bake(SnapshotId, Oid),
    /// Renew the leases now.
    Lease,
    /// Collect the store now.
    Collect,
}

/// The operation name of a lease renewal in events. Fields: `commits`
/// (asked for) and `unknown` (commits the server does not have).
pub const OP_LEASE: &str = "lease.renew";

/// Jobs the queue holds at most.
pub const MAX_JOBS: usize = 256;

/// The share of `store.max_bytes` at which a collection is asked for.
const COLLECT_AT_PERCENT: u64 = 90;

/// How often the background worker looks at the size of the store.
const STORE_CHECK_PERIOD: Duration = Duration::from_secs(60);

/// The bound of a `Collect` call: it rewrites segments.
const COLLECT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// The first and the longest back-off of a reap or a timer that failed.
const BACKOFF: (Duration, Duration) = (Duration::from_millis(250), Duration::from_secs(30));

/// How soon the background worker looks again when a lease renewal
/// found no live commit. An agent starts with none in memory until its
/// ref watch has resolved the pinned refs, and a new node has none
/// until its first ref event: without a second look the first lease of
/// a pinned commit would wait a whole `lease.renew_secs`.
const LEASE_RECHECK: Duration = Duration::from_secs(2);

/// How long the reap worker waits for a job before it looks at the
/// condemned worktrees.
const REAP_IDLE: Duration = Duration::from_secs(1);

/// The queue of the background worker.
#[derive(Debug, Default)]
pub(crate) struct Jobs {
    queue: Mutex<VecDeque<Job>>,
    ready: Condvar,
}

impl Jobs {
    /// Wake the worker: the agent shuts down.
    pub(crate) fn wake(&self) {
        drop(lock(&self.queue));
        self.ready.notify_all();
    }
}

/// Put a job in the queue of the background worker. Returns whether it
/// was added: a job that waits already is not added twice, and a full
/// queue takes none.
pub fn queue(agent: &Agent, job: Job) -> bool {
    let jobs = &agent.background().jobs;
    let mut waiting = lock(&jobs.queue);
    if waiting.len() >= MAX_JOBS || waiting.contains(&job) {
        return false;
    }
    waiting.push_back(job);
    drop(waiting);
    jobs.ready.notify_one();
    true
}

/// The jobs that wait for the background worker.
#[must_use]
pub fn queued(agent: &Agent) -> Vec<Job> {
    lock(&agent.background().jobs.queue).iter().cloned().collect()
}

/// The next job, waiting up to `wait` for one.
fn next_job(agent: &Agent, wait: Duration) -> Option<Job> {
    let jobs = &agent.background().jobs;
    let deadline = Instant::now() + wait;
    let mut waiting = lock(&jobs.queue);
    loop {
        if let Some(job) = waiting.pop_front() {
            return Some(job);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left == Duration::ZERO || agent.is_shutting_down() {
            return None;
        }
        waiting = jobs
            .ready
            .wait_timeout(waiting, left)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
}

/// Run one reap, on the reap worker. The lifecycle emits its
/// `worktree.reap` event; the agent's memory is kept in step with what
/// became of the record ([`Agent::finish_reap`]).
pub fn reap(agent: &Agent, job: &ReapJob) -> Result<Reaped, AgentError> {
    agent.finish_reap(job)
}

/// Run the reap worker until the agent shuts down and its queue is
/// empty: take the queue from the connection threads, run each job,
/// try a failed one again after a back-off that doubles per failure,
/// and delete condemned worktrees whose overlays are gone.
pub fn reap_worker(agent: &Agent) {
    agent.claim_reaps();
    // Jobs that failed: when to try again, and after how long a wait.
    let mut retries: BTreeMap<WorktreeId, (Instant, Duration)> = BTreeMap::new();
    loop {
        let now = Instant::now();
        let due: Vec<WorktreeId> =
            retries.iter().filter(|(_, (at, _))| *at <= now).map(|(id, _)| *id).collect();
        let job = match due.first() {
            Some(id) => Some(ReapJob { id: *id }),
            None => {
                let next_retry = retries.values().map(|(at, _)| *at).min();
                let wait = next_retry
                    .map_or(REAP_IDLE, |at| at.saturating_duration_since(now).min(REAP_IDLE));
                agent.next_reap(wait)
            }
        };
        match job {
            Some(job) => match reap(agent, &job) {
                Ok(_) => {
                    retries.remove(&job.id);
                }
                Err(_) => {
                    // The lifecycle reported the failure in its event.
                    let wait = retries
                        .get(&job.id)
                        .map_or(BACKOFF.0, |(_, last)| (*last * 2).min(BACKOFF.1));
                    retries.insert(job.id, (Instant::now() + wait, wait));
                }
            },
            None => {
                // Not on a detached volume: its owner may be unmounting
                // it, and any call of the lifecycle would load it again.
                if !agent.is_detached() {
                    let _ = agent.deps().lifecycle.delete_condemned();
                }
                if agent.is_shutting_down() {
                    // What is left failed and waits for a retry: the
                    // records are `removing`, and the next start
                    // resumes them.
                    break;
                }
            }
        }
    }
}

/// Every live commit the agent's own state names: the current commit of
/// each pinned ref, the base of each record that is not being deleted,
/// and the base of each create in flight (architecture, section 8.4).
/// snapfs adds its pins (`hr_api::snapfs`, "Pins").
///
/// The creates in flight are read before the records, so that a create
/// that ends in between is in one of the two.
pub fn live_commits(agent: &Agent) -> Result<Vec<LiveCommit>, AgentError> {
    let in_flight = agent.creates_in_flight();
    let records = agent.deps().lifecycle.list()?;
    // By commit; true when a pinned ref names it.
    let mut live: BTreeMap<Oid, bool> = BTreeMap::new();
    for commit in in_flight {
        live.entry(commit).or_insert(false);
    }
    for record in records.iter().filter(|record| !record.deleting) {
        live.entry(record.base).or_insert(false);
    }
    for (_, commit, _) in agent.pinned() {
        live.insert(commit, true);
    }
    Ok(live.into_iter().map(|(commit, pinned)| LiveCommit { commit, pinned }).collect())
}

/// Renew the lease on every live commit of the node: one `Lease` call.
/// Returns the number of commits the server does not have, or `None`
/// when the node has no live commit and nothing was asked.
fn renew_leases(agent: &Agent) -> Result<Option<u64>, AgentError> {
    let deps = agent.deps();
    let commits: Vec<Oid> = live_commits(agent)?.into_iter().map(|live| live.commit).collect();
    if commits.is_empty() {
        return Ok(None);
    }
    let started = Instant::now();
    let duration = Duration::from_secs(deps.config.lease.duration_secs);
    deps.counters.inc(Counter::FetchLeaseCalls);
    let granted = deps.upstream.lease(&commits, duration);
    agent.note_server(!matches!(
        &granted,
        Err(UpstreamError::Unavailable(_) | UpstreamError::Timeout(_))
    ));
    let mut event = Event::ok(PROCESS, OP_LEASE, deps.clock.realtime_ns(), elapsed_ns(started));
    event.counters.insert(Counter::FetchLeaseCalls.name().to_owned(), 1);
    event.fields.insert("commits".to_owned(), commits.len().into());
    match granted {
        Ok(grants) => {
            // A commit the server does not have is not kept: its
            // worktree reads what the node holds and nothing more.
            let unknown = commits
                .iter()
                .filter(|commit| {
                    !grants.iter().any(|grant| {
                        grant.commit == **commit && grant.kept_until_unix_secs.is_some()
                    })
                })
                .count();
            let unknown = u64::try_from(unknown).unwrap_or(u64::MAX);
            event.fields.insert("unknown".to_owned(), unknown.into());
            deps.events.emit(&event);
            Ok(Some(unknown))
        }
        Err(error) => {
            let error = AgentError::Server(error);
            deps.events.emit(&event.failed(&error));
            Err(error)
        }
    }
}

/// Ask snapfs to collect the store by liveness, then delete the
/// templates beyond the retention rule.
fn collect(agent: &Agent) -> Result<(), AgentError> {
    let deps = agent.deps();
    let live = live_commits(agent)?;
    let commits: Vec<Oid> = live.iter().map(|live| live.commit).collect();
    let started = Instant::now();
    let collected = agent.snapfs(&SnapfsRequest::Collect { live }, COLLECT_TIMEOUT);
    let mut event =
        Event::ok(PROCESS, op::STORE_COLLECT, deps.clock.realtime_ns(), elapsed_ns(started));
    match collected {
        Ok(SnapfsReply::Collected { bytes_before, bytes_after, commits_dropped }) => {
            event.fields.insert("bytes_before".to_owned(), bytes_before.into());
            event.fields.insert("bytes_after".to_owned(), bytes_after.into());
            event.fields.insert("commits_dropped".to_owned(), commits_dropped.into());
            let pruned = deps.lifecycle.templates().prune(&commits)?;
            event.fields.insert("templates_pruned".to_owned(), pruned.into());
            deps.events.emit(&event);
            Ok(())
        }
        Ok(other) => {
            let error = AgentError::Invalid(format!(
                "snapfs answered Collect with another reply: {other:?}"
            ));
            deps.events.emit(&event.failed(&error));
            Err(error)
        }
        Err(error) => {
            deps.events.emit(&event.failed(&error));
            Err(error)
        }
    }
}

/// Run one job of the background worker.
///
/// A bake of a commit that is no longer live is skipped: the worktree
/// that wanted the template is gone, and nothing keeps the snapshot.
pub fn run(agent: &Agent, job: &Job) -> Result<(), AgentError> {
    match job {
        Job::Bake(snapshot, root_tree) => {
            if agent.live_root(&snapshot.commit).is_some() {
                crate::bake::bake(agent, snapshot, root_tree)?;
            }
            Ok(())
        }
        Job::Lease => renew_leases(agent).map(|_| ()),
        Job::Collect => collect(agent),
    }
}

/// Whether the node store is near its cap, as snapfs reports its size.
/// `false` when snapfs does not answer.
fn store_near_cap(agent: &Agent) -> bool {
    let cap = agent.deps().config.store.max_bytes;
    match agent.snapfs(&SnapfsRequest::Stats, SNAPFS_QUICK) {
        Ok(SnapfsReply::Stats { gauges, .. }) => gauges.get("store.bytes").is_some_and(|bytes| {
            u128::from(*bytes) * 100 >= u128::from(cap) * u128::from(COLLECT_AT_PERCENT)
        }),
        _ => false,
    }
}

/// Run the background worker until the agent shuts down: the jobs of
/// the queue, a lease renewal at start and every `lease.renew_secs`,
/// and a collection when the store nears its cap. A timer that fails is
/// tried again after a back-off that doubles up to the timer's period;
/// a renewal that found nothing to renew is tried again after
/// [`LEASE_RECHECK`], which costs no call to the server.
pub fn work(agent: &Agent) {
    let config = &agent.deps().config;
    let lease_period = Duration::from_secs(config.lease.renew_secs.max(1));
    let mut next_lease = Instant::now();
    let mut lease_backoff = BACKOFF.0;
    let mut next_store_check = Instant::now() + STORE_CHECK_PERIOD;
    let mut collect_backoff = STORE_CHECK_PERIOD;
    while !agent.is_shutting_down() {
        let now = Instant::now();
        if now >= next_lease {
            match renew_leases(agent) {
                Ok(Some(_)) => {
                    next_lease = Instant::now() + lease_period;
                    lease_backoff = BACKOFF.0;
                }
                Ok(None) => {
                    next_lease = Instant::now() + LEASE_RECHECK.min(lease_period);
                    lease_backoff = BACKOFF.0;
                }
                // The failure is in the renewal's event.
                Err(_) => {
                    next_lease = Instant::now() + lease_backoff.min(lease_period);
                    lease_backoff = (lease_backoff * 2).min(BACKOFF.1);
                }
            }
            continue;
        }
        if now >= next_store_check {
            next_store_check = now + STORE_CHECK_PERIOD;
            if store_near_cap(agent) {
                if run(agent, &Job::Collect).is_ok() {
                    collect_backoff = STORE_CHECK_PERIOD;
                } else {
                    // A collection that cannot run is not asked for
                    // every minute.
                    collect_backoff =
                        (collect_backoff * 2).min(lease_period.max(STORE_CHECK_PERIOD));
                    next_store_check = now + collect_backoff;
                }
            }
            continue;
        }
        let wait = next_lease.min(next_store_check).saturating_duration_since(now);
        if let Some(job) = next_job(agent, wait) {
            // The failure is in the job's event.
            let _ = run(agent, &job);
        }
    }
}

#[cfg(test)]
mod tests;
