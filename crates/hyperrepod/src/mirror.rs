//! Upkeep of the node mirror.
//!
//! The mirror is a bare repository written only by stock git. Every
//! worktree's common dir names it in `objects/info/alternates`, so
//! history is complete without a promisor remote or a shallow file
//! (architecture, section 7.6; INV-HISTORY-COMPLETE).
//!
//! - **Fetch**: stock `git fetch` from the server's mirror, at most once
//!   per `mirror.fetch_min_interval_ms`, with `fetch.unpackLimit=1` so
//!   that each fetch leaves one pack. The refspecs are
//!   `+refs/heads/*:refs/heads/*`, `+refs/tags/*:refs/tags/*` and
//!   `+refs/hyperrepo/leases/*:refs/hyperrepo/leases/*`, without
//!   `--prune`: the node keeps what it fetched, and a leased commit
//!   whose branch was deleted upstream arrives under its lease ref.
//! - **Repack**: stock `git repack --geometric=2 -d` when the pack count
//!   exceeds `mirror.repack_above_packs`. It merges packs and drops no
//!   object (B-MIRROR-PACKS).
//! - **Wait**: a create at a commit the mirror lacks waits for a fetch
//!   that brings it, up to the request's bound (Q-GIT-2).
//!
//! ## One git process at a time
//!
//! A fetch and a repack never run together, and two fetches never do.
//! The gate is a flag under a mutex, set by the thread that runs git
//! and cleared when git has ended: no mutex is held across the
//! subprocess (`docs/design/02-crates-and-interfaces.md`, section 11).
//! A caller that finds a fetch running waits for it and looks again. If
//! the commit is still absent it wants the next fetch: the one that ran
//! may have asked the server for its refs before the commit was there.
//! Every caller that waits shares that next fetch, so a burst of ref
//! events costs two fetches, not one each.
//!
//! ## What git is told on every call
//!
//! The settings ride on the command line and are not written to the
//! mirror's configuration, so a mirror cannot drift from them:
//! `fetch.unpackLimit=1`, `gc.auto=0` and `maintenance.auto=false`: the
//! agent owns upkeep, and no detached git process outlives a call.
//!
//! ## The URL
//!
//! `mirror.url`, or when that is empty the URL the server reports in
//! `ResolveRef`. The agent asks once and remembers; the ref watch tells
//! this module every URL it hears ([`note_url`]).
//!
//! ## A commit no ref reaches
//!
//! `hr create --base <commit>` may name a commit that no branch, tag or
//! lease ref of the server reaches. The ref fetch does not bring it, so
//! [`ensure_commit`] then asks for the commit by id. A server that
//! refuses a fetch by id leaves the commit absent, and the create fails
//! with `agent.history_absent` when its bound has passed.

use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use hr_api::Event;
use hr_api::event::op;
use hr_core::Oid;
use hr_fetch::UpstreamError;
use hr_fetch::upstream::RefQuery;
use hr_worktree::WorktreeError;
use hr_worktree::git::{GitCall, GitOutput};

use crate::AgentError;
use crate::agent::{Agent, PROCESS, elapsed_ns, lock};

/// The refspecs of the mirror fetch: branches, tags and the server's
/// lease refs, each into its own namespace.
pub const FETCH_REFSPECS: [&str; 3] = [
    "+refs/heads/*:refs/heads/*",
    "+refs/tags/*:refs/tags/*",
    "+refs/hyperrepo/leases/*:refs/hyperrepo/leases/*",
];

/// The settings of every git call in the mirror, before the subcommand.
const SETTINGS: [&str; 6] =
    ["-c", "fetch.unpackLimit=1", "-c", "gc.auto=0", "-c", "maintenance.auto=false"];

/// How many bytes of git's stderr an error carries.
const STDERR_KEPT: usize = 2_000;

/// What one upkeep pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Upkeep {
    /// Whether a fetch ran.
    pub fetched: bool,
    /// Whether a repack ran.
    pub repacked: bool,
    /// Packs in the mirror afterwards.
    pub packs: u32,
}

/// The gate of the mirror and what the agent remembers about it.
#[derive(Debug, Default)]
pub(crate) struct State {
    inner: Mutex<Inner>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Inner {
    /// A git process runs in the mirror.
    busy: bool,
    /// Ref fetches started so far.
    started: u64,
    /// The number of the last ref fetch that ended, and how.
    ended: u64,
    /// The failure of fetch `ended`, as its error's text and stderr.
    failure: Option<String>,
    /// When the last ref fetch started.
    last_start: Option<Instant>,
    /// The URL the server reported.
    url: Option<String>,
    /// Set when a fetch left more packs than the threshold: the upkeep
    /// thread repacks without waiting for its period.
    repack_wanted: bool,
}

impl State {
    /// Wake every waiter: the agent shuts down.
    pub(crate) fn wake(&self) {
        drop(lock(&self.inner));
        self.changed.notify_all();
    }
}

/// The gate, held: cleared on drop, so that a failure between the two
/// ends of a git call never leaves the mirror closed.
struct Busy<'a> {
    state: &'a State,
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        lock(&self.state.inner).busy = false;
        self.state.changed.notify_all();
    }
}

/// Take the gate, waiting until `deadline` for the process that holds
/// it. `None` at the deadline and at shutdown.
fn enter<'a>(agent: &'a Agent, deadline: Instant) -> Option<Busy<'a>> {
    let state = &agent.background().mirror;
    let mut inner = lock(&state.inner);
    loop {
        if agent.is_shutting_down() {
            return None;
        }
        if !inner.busy {
            inner.busy = true;
            return Some(Busy { state });
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left == Duration::ZERO {
            return None;
        }
        inner = state
            .changed
            .wait_timeout(inner, left)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
}

/// Run stock git in the mirror, as the agent's own user: the mirror is
/// the agent's.
fn git(agent: &Agent, args: &[&str]) -> Result<GitOutput, AgentError> {
    let mirror = agent.mirror();
    let mut all: Vec<&str> = SETTINGS.to_vec();
    all.extend_from_slice(args);
    let call = GitCall { cwd: &mirror, args: &all, env: &[], run_as: None };
    Ok(agent.deps().lifecycle.deps().git.run(&call).map_err(WorktreeError::from)?)
}

/// The failure of a git call that must succeed.
fn failed(what: &'static str, output: &GitOutput) -> AgentError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut cut = stderr.len().min(STDERR_KEPT);
    while !stderr.is_char_boundary(cut) {
        cut -= 1;
    }
    AgentError::Mirror { what, detail: stderr[..cut].trim_end().to_owned() }
}

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> AgentError {
    let path = path.display().to_string();
    move |source| AgentError::Io { op, path, source }
}

/// Whether the mirror is a git directory yet.
fn exists(mirror: &Path) -> bool {
    mirror.join("HEAD").exists()
}

/// Make the mirror, when it is not there: stock `git init --bare`.
fn ensure_exists(agent: &Agent) -> Result<(), AgentError> {
    let mirror = agent.mirror();
    if exists(&mirror) {
        return Ok(());
    }
    std::fs::create_dir_all(&mirror).map_err(io_error("create", &mirror))?;
    let made = git(agent, &["init", "--quiet", "--bare", "."])?;
    if made.success() { Ok(()) } else { Err(failed("init", &made)) }
}

/// Packs in the mirror.
#[must_use]
pub fn packs(agent: &Agent) -> u32 {
    let dir = agent.mirror().join("objects").join("pack");
    u32::try_from(crate::agent::count_files(&dir, "pack")).unwrap_or(u32::MAX)
}

/// Whether the mirror holds a commit: one stock git process, none when
/// there is no mirror yet.
pub fn holds(agent: &Agent, commit: &Oid) -> Result<bool, AgentError> {
    if !exists(&agent.mirror()) {
        return Ok(false);
    }
    let object = format!("{commit}^{{commit}}");
    Ok(git(agent, &["cat-file", "-e", &object])?.success())
}

/// Remember the mirror URL the server reported in a `ResolveRef`
/// response.
pub fn note_url(agent: &Agent, url: &str) {
    if !url.is_empty() {
        lock(&agent.background().mirror.inner).url = Some(url.to_owned());
    }
}

/// The URL to fetch from: the configured one, else the one the server
/// reports, asked once.
fn url(agent: &Agent) -> Result<String, AgentError> {
    let config = &agent.deps().config;
    if !config.mirror.url.is_empty() {
        return Ok(config.mirror.url.clone());
    }
    if let Some(url) = lock(&agent.background().mirror.inner).url.clone() {
        return Ok(url);
    }
    // No lock is held across the call.
    let query = RefQuery { refs: config.repo.pinned_refs.clone(), ..RefQuery::default() };
    let resolution = agent.deps().upstream.resolve(&query);
    agent.note_server(!matches!(
        &resolution,
        Err(UpstreamError::Unavailable(_) | UpstreamError::Timeout(_))
    ));
    let reported = resolution?.server.mirror_url;
    if reported.is_empty() {
        return Err(AgentError::Mirror {
            what: "find the URL of",
            detail: "mirror.url is not set and the server reports no mirror URL".to_owned(),
        });
    }
    note_url(agent, &reported);
    Ok(reported)
}

/// One fetch under the gate: the refs, or one commit by id.
fn fetch_under_gate(agent: &Agent, by_id: Option<&Oid>) -> Result<(), AgentError> {
    let started = Instant::now();
    let result = (|| {
        let url = url(agent)?;
        ensure_exists(agent)?;
        let id = by_id.map(Oid::to_string);
        let mut args =
            vec!["fetch", "--quiet", "--no-tags", "--no-auto-maintenance", "--no-write-fetch-head"];
        args.push(&url);
        match &id {
            Some(id) => args.push(id),
            None => args.extend_from_slice(&FETCH_REFSPECS),
        }
        let output = git(agent, &args)?;
        if output.success() { Ok(()) } else { Err(failed("fetch", &output)) }
    })();
    let found = packs(agent);
    emit(agent, started, by_id.map_or("fetch", |_| "fetch_by_id"), found, result.as_ref().err());
    if found > agent.deps().config.mirror.repack_above_packs {
        let state = &agent.background().mirror;
        lock(&state.inner).repack_wanted = true;
        state.changed.notify_all();
    }
    result
}

/// The event of one git call in the mirror.
fn emit(agent: &Agent, started: Instant, action: &str, packs: u32, error: Option<&AgentError>) {
    let deps = agent.deps();
    let mut event =
        Event::ok(PROCESS, op::MIRROR_UPKEEP, deps.clock.realtime_ns(), elapsed_ns(started));
    event.fields.insert("action".to_owned(), action.into());
    event.fields.insert("packs".to_owned(), packs.into());
    let event = match error {
        Some(error) => event.failed(error),
        None => event,
    };
    deps.events.emit(&event);
}

/// Wait until no git process runs in the mirror, at most until
/// `deadline`. Returns whether one ran when the call began.
fn wait_while_busy(agent: &Agent, deadline: Instant) -> bool {
    let state = &agent.background().mirror;
    let mut inner = lock(&state.inner);
    let waited = inner.busy;
    while inner.busy && !agent.is_shutting_down() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left == Duration::ZERO {
            break;
        }
        inner = state
            .changed
            .wait_timeout(inner, left)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
    waited
}

/// How a wait for a ref fetch ended.
enum Fetched {
    /// A fetch that started after the call has ended well.
    Done,
    /// The bound passed first: another git process held the mirror, or
    /// the next fetch was not due yet.
    NotInTime,
}

/// A ref fetch that starts after this call: run it, or share the one
/// another thread starts. Waits until `deadline` for the gate and for
/// `mirror.fetch_min_interval_ms` since the last fetch started.
fn fetch_refs(agent: &Agent, deadline: Instant) -> Result<Fetched, AgentError> {
    let state = &agent.background().mirror;
    let interval = Duration::from_millis(agent.deps().config.mirror.fetch_min_interval_ms);
    let mut inner = lock(&state.inner);
    // The first fetch that starts from now on.
    let wanted = inner.started + 1;
    loop {
        if inner.ended >= wanted {
            return match &inner.failure {
                None => Ok(Fetched::Done),
                Some(detail) => Err(AgentError::Mirror { what: "fetch", detail: detail.clone() }),
            };
        }
        if agent.is_shutting_down() {
            return Err(AgentError::ShuttingDown);
        }
        let now = Instant::now();
        // When this thread may start a fetch: no git runs, none was
        // started in between that this call can share, and the last
        // one started long enough ago.
        let due = inner.last_start.map_or(now, |last| last + interval);
        let wait = if inner.busy || inner.started >= wanted {
            deadline.saturating_duration_since(now)
        } else if due > now {
            due.min(deadline).saturating_duration_since(now)
        } else {
            inner.busy = true;
            inner.started += 1;
            inner.last_start = Some(now);
            let number = inner.started;
            drop(inner);
            let gate = Busy { state };
            let result = fetch_under_gate(agent, None);
            inner = lock(&state.inner);
            inner.ended = number;
            inner.failure = result.as_ref().err().map(|error| match error {
                AgentError::Mirror { detail, .. } => detail.clone(),
                other => other.to_string(),
            });
            drop(inner);
            drop(gate);
            return result.map(|()| Fetched::Done);
        };
        if wait == Duration::ZERO {
            return Ok(Fetched::NotInTime);
        }
        inner = state
            .changed
            .wait_timeout(inner, wait)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
}

/// Make the mirror hold a commit, fetching if it does not, within
/// `bound`.
///
/// Each round waits for the git process that runs in the mirror, if
/// one does, and looks again; then it is a ref fetch that started after
/// the round looked and, when the commit is still absent, a fetch of
/// the commit by id. Rounds
/// are `mirror.fetch_min_interval_ms` apart and end at the bound with
/// `agent.history_absent`. A fetch that fails ends the wait at once:
/// the caller reports it, and a ref event is tried again.
pub fn ensure_commit(agent: &Agent, commit: &Oid, bound: Duration) -> Result<(), AgentError> {
    let deadline = Instant::now() + bound;
    let mut refused = String::new();
    loop {
        if holds(agent, commit)? {
            return Ok(());
        }
        let absent =
            |detail: String| AgentError::HistoryAbsent { commit: commit.to_string(), detail };
        // A fetch that runs already may bring the commit: only when it
        // did not is another one asked for.
        if wait_while_busy(agent, deadline) && holds(agent, commit)? {
            return Ok(());
        }
        if matches!(fetch_refs(agent, deadline)?, Fetched::NotInTime) {
            return Err(absent(refused));
        }
        if holds(agent, commit)? {
            return Ok(());
        }
        // No ref of the server reaches it: ask for the commit itself.
        if let Some(gate) = enter(agent, deadline) {
            let by_id = fetch_under_gate(agent, Some(commit));
            drop(gate);
            match by_id {
                Ok(()) if holds(agent, commit)? => return Ok(()),
                Ok(()) => {}
                Err(AgentError::Mirror { detail, .. }) => refused = detail,
                Err(other) => return Err(other),
            }
        }
        if Instant::now() >= deadline || agent.is_shutting_down() {
            return Err(absent(refused));
        }
    }
}

/// One upkeep pass: fetch if due, repack if needed.
///
/// A fetch is due when none started within
/// `mirror.fetch_min_interval_ms`. A repack is needed when the mirror
/// holds more packs than `mirror.repack_above_packs`.
pub fn upkeep(agent: &Agent) -> Result<Upkeep, AgentError> {
    let state = &agent.background().mirror;
    let config = &agent.deps().config.mirror;
    let interval = Duration::from_millis(config.fetch_min_interval_ms);
    let bound = Duration::from_millis(agent.deps().config.server.call_timeout_ms);
    let mut done = Upkeep::default();
    let due = lock(&state.inner).last_start.is_none_or(|last| last.elapsed() >= interval);
    let fetched = if due {
        done.fetched = true;
        match fetch_refs(agent, Instant::now() + bound) {
            Ok(Fetched::Done) => Ok(()),
            Ok(Fetched::NotInTime) => Err(AgentError::Mirror {
                what: "fetch",
                detail: "another fetch or a repack did not end within the bound".to_owned(),
            }),
            Err(error) => Err(error),
        }
    } else {
        Ok(())
    };
    // A repack is tried also after a fetch that failed: the packs of
    // earlier fetches are there all the same.
    lock(&state.inner).repack_wanted = false;
    if packs(agent) > config.repack_above_packs
        && let Some(gate) = enter(agent, Instant::now() + bound)
    {
        let started = Instant::now();
        let output = git(agent, &["repack", "--geometric=2", "-d", "--quiet"]);
        drop(gate);
        let result = match output {
            Ok(output) if output.success() => Ok(()),
            Ok(output) => Err(failed("repack", &output)),
            Err(error) => Err(error),
        };
        emit(agent, started, "repack", packs(agent), result.as_ref().err());
        result?;
        done.repacked = true;
    }
    done.packs = packs(agent);
    fetched.map(|()| done)
}

/// How often the upkeep thread runs a pass when nothing asks for one.
pub const UPKEEP_PERIOD: Duration = Duration::from_secs(60);

/// Run upkeep until the agent shuts down: a pass at once, then one
/// every [`UPKEEP_PERIOD`], and one as soon as a fetch of the ref watch
/// or of a create left more packs than the threshold. A pass that fails
/// is reported in its event and tried again at the next period.
pub fn run(agent: &Agent) {
    let state = &agent.background().mirror;
    while !agent.is_shutting_down() {
        // The failure is in the pass's `mirror.upkeep` event.
        let _ = upkeep(agent);
        let deadline = Instant::now() + UPKEEP_PERIOD;
        let mut inner = lock(&state.inner);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if inner.repack_wanted || left == Duration::ZERO || agent.is_shutting_down() {
                break;
            }
            inner = state
                .changed
                .wait_timeout(inner, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

#[cfg(test)]
mod tests;
