//! Index template baking (architecture, section 7.3).
//!
//! For one commit and view:
//!
//! 1. A template worktree, made by the normal create path: it gets the
//!    native index (`hr_worktree::template::native_index`) with its own
//!    creation token, and the lowest free slot.
//! 2. One stock `git status --porcelain=v2` in it, as the view's owner,
//!    with the hook on and the agent answering it with the creation
//!    token and no path ([`Agent::begin_bake`]). Its output must be
//!    empty and its stderr must be empty; anything else fails the bake.
//!    Git adds the untracked cache and writes the index.
//! 3. `TemplateCache::store` with the index git wrote and the slot path
//!    it was baked at. An index without an untracked cache, without the
//!    creation token or with an entry git does not vouch for is refused
//!    there: a template is delivered as it is, so it must be right.
//! 4. The template worktree is removed, by force, and reaped on the
//!    baking thread. Templates beyond the retention rule are deleted.
//!
//! Delivery patches the slot path and the worktree id, so the slot a
//! template was baked at does not matter and no slot is reserved for
//! it (`hr_worktree::template`).
//!
//! One bake at a time ([`Gate`]): a bake is a status of the whole tree,
//! and two of them would only slow each other. Pinned commits are baked
//! after pre-warm (through a mount that was not pre-warmed the status
//! took 4.3 to 5.3 s); any other commit is baked after its first
//! creation, off the request path.
//!
//! The caller keeps the precondition of a create: the snapshot is
//! visible (the commit is live, or the caller holds its pin), the
//! mirror holds the commit and the tree store handle has seen its
//! trees.
//!
//! No bake starts while the volume is detached (`Agent::is_detached`):
//! a bake mounts a worktree, and `hr detach` promised that nothing is
//! mounted from the volume.
//!
//! ## Nobody's worktree
//!
//! A template worktree is the agent's own: nobody asked for it. Its
//! name starts with [`TEMPLATE_NAME_PREFIX`], which no request may use
//! for a name, so the record says what it is from its first write.
//! `hr list` shows it to root only, and only root may remove or fork
//! it: a user who removed it would fail the bake.
//!
//! ## A bake that was cut short
//!
//! A template worktree is marked by an empty file `wt/<id>/baking`,
//! written right after its creation. An agent that stops during a bake
//! leaves a live record; the next agent finds the mark and removes the
//! worktree before it starts its background threads
//! ([`discard_leftovers`]), as it removes every worktree with a
//! template's name. The mark is not in the table of durable formats:
//! losing it leaves the name, and losing both leaves a clean worktree
//! of the repository's owner in `hr list`, never a wrong template.
//!
//! Checks on every change to this module or to the native writer
//! (INV-INDEX-EQUIV): a patched template equals an index stock git baked
//! at that slot.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use hr_api::Event;
use hr_api::control::Step;
use hr_api::event::op;
use hr_common::{Counter, SnapshotId, WorktreeId};
use hr_core::Oid;
use hr_worktree::git::GitCall;
use hr_worktree::lifecycle::CreateSpec;
use hr_worktree::template::TemplateKey;
use hr_worktree::{Record, WorktreeError, gitdir};

use crate::AgentError;
use crate::agent::{Agent, PROCESS, elapsed_ns, lock};

/// The gate of the template bakes: one at a time. A flag under a mutex,
/// not a mutex held across the bake.
#[derive(Debug, Default)]
pub(crate) struct Gate {
    baking: Mutex<bool>,
    ended: Condvar,
}

/// The gate, held.
struct Turn<'a> {
    gate: &'a Gate,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *lock(&self.gate.baking) = false;
        self.gate.ended.notify_one();
    }
}

impl Gate {
    /// Wait for the bake that runs, then take the gate.
    fn enter(&self) -> Turn<'_> {
        let mut baking = lock(&self.baking);
        while *baking {
            baking = self.ended.wait(baking).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *baking = true;
        Turn { gate: self }
    }
}

/// The names of the timed steps of a bake, in order.
pub mod step {
    /// The template worktree.
    pub const CREATE: &str = "create";
    /// The status that adds the untracked cache.
    pub const STATUS: &str = "status";
    /// The template file, synced.
    pub const STORE: &str = "store";
    /// The removal of the template worktree.
    pub const REMOVE: &str = "remove";
}

/// How the name of every template worktree starts. A name a request
/// gives must not start with it (`Agent::create`, `Agent::fork`).
pub const TEMPLATE_NAME_PREFIX: &str = ".hr-template.";

/// Whether a record is a template worktree of the agent's own making.
#[must_use]
pub fn is_template(record: &Record) -> bool {
    record.name.starts_with(TEMPLATE_NAME_PREFIX)
}

/// The name of the template worktree of a snapshot: the prefix, the
/// commit's first 12 digits and the view's owner. One bake runs at a
/// time, so one such name is live at a time.
fn template_name(snapshot: &SnapshotId) -> String {
    let commit = snapshot.commit.to_string();
    format!("{TEMPLATE_NAME_PREFIX}{}.{}", &commit[..12], snapshot.view.uid)
}

/// The mark of a template worktree.
fn mark_path(agent: &Agent, id: WorktreeId) -> PathBuf {
    agent.deps().lifecycle.volume().worktree(id).join("baking")
}

fn failure(snapshot: &SnapshotId, reason: String) -> AgentError {
    AgentError::Bake { commit: snapshot.commit.to_string(), reason }
}

/// What is shown of an output that should have been empty.
fn excerpt(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut cut = text.len().min(400);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text[..cut].trim_end().to_owned()
}

/// Remove a template worktree: forced, and reaped here, so that the
/// slot and the directory are free when the bake returns. A reap that
/// cannot end now goes to the reap queue.
fn discard(agent: &Agent, id: WorktreeId) -> Result<(), AgentError> {
    let removal = agent.deps().lifecycle.remove(id, true)?;
    // The record no longer answers a hook and its base leaves the live
    // map before the reap that deletes it.
    agent.forget(id);
    agent.rebuild_bases()?;
    if let Some(job) = removal.reap
        && agent.finish_reap(&job).is_err()
    {
        agent.queue_reap(job);
    }
    Ok(())
}

/// Steps 2 and 3 in a template worktree that exists.
fn bake_in(
    agent: &Agent,
    record: &Record,
    key: &TemplateKey,
    timed: &mut Vec<Step>,
    last: &mut Instant,
) -> Result<(), AgentError> {
    let lifecycle = &agent.deps().lifecycle;
    let snapshot = record.snapshot();
    let slot = record
        .slot
        .ok_or_else(|| failure(&snapshot, "the template worktree has no slot".to_owned()))?;
    let slot_path = lifecycle.slot_path(slot);
    let mut end = |name: &str| {
        timed.push(Step { name: name.to_owned(), dur_ns: elapsed_ns(*last) });
        *last = Instant::now();
    };

    // The hook is on: git asks the agent, which answers a marked
    // worktree with its creation token and no path. Optional locks are
    // on: this status is the one that must write the index.
    let status = {
        let _marked = agent.begin_bake(record.id);
        let args = ["status", "--porcelain=v2"];
        let env = [("GIT_OPTIONAL_LOCKS", OsString::from("1"))];
        let call = GitCall {
            cwd: &slot_path,
            args: &args,
            env: &env,
            run_as: lifecycle.git_user(Some(record)),
        };
        lifecycle.deps().git.run(&call).map_err(WorktreeError::from)?
    };
    end(step::STATUS);
    if !status.success() || !status.stdout.is_empty() || !status.stderr.is_empty() {
        return Err(failure(
            &snapshot,
            format!(
                "git status of a new worktree exited with {:?}, printed {:?} and reported {:?}",
                status.code,
                excerpt(&status.stdout),
                excerpt(&status.stderr)
            ),
        ));
    }
    let index_path = gitdir::index_path(&lifecycle.volume().gitdir(record.id));
    let index = std::fs::read(&index_path).map_err(|source| AgentError::Io {
        op: "read",
        path: index_path.display().to_string(),
        source,
    })?;
    lifecycle.templates().store(key, &index, Some(&slot_path))?;
    end(step::STORE);
    Ok(())
}

/// Steps 1 to 4 under the gate.
fn bake_steps(
    agent: &Agent,
    snapshot: &SnapshotId,
    root_tree: &Oid,
    key: &TemplateKey,
    timed: &mut Vec<Step>,
) -> Result<(), AgentError> {
    let lifecycle = &agent.deps().lifecycle;
    let mut last = Instant::now();
    let spec = CreateSpec {
        tier: agent.create_tier()?,
        snapshot: *snapshot,
        root_tree: *root_tree,
        branch: None,
        name: Some(template_name(snapshot)),
        link: None,
    };
    let created = lifecycle.create(&spec)?;
    let id = created.record.id;
    let mark = mark_path(agent, id);
    let marked = std::fs::write(&mark, b"").map_err(|source| AgentError::Io {
        op: "write",
        path: mark.display().to_string(),
        source,
    });
    timed.push(Step { name: step::CREATE.to_owned(), dur_ns: elapsed_ns(last) });
    last = Instant::now();

    let baked = match marked {
        // A template was there after all: the create delivered it, and
        // its index is a patched copy, not a bake.
        Ok(()) if created.template_hit => Ok(()),
        Ok(()) => bake_in(agent, &created.record, key, timed, &mut last),
        Err(error) => Err(error),
    };
    let discarded = discard(agent, id);
    timed.push(Step { name: step::REMOVE.to_owned(), dur_ns: elapsed_ns(last) });
    // The first failure is the one reported.
    baked.and(discarded)
}

/// Bake and store the template of a snapshot. Returns whether one was
/// baked (`false`: it existed).
///
/// Emits one `template.bake` event per bake that ran, and counts it in
/// `template.bakes` or `template.bake.failures`.
pub fn bake(agent: &Agent, snapshot: &SnapshotId, root_tree: &Oid) -> Result<bool, AgentError> {
    let deps = agent.deps();
    let lifecycle = &deps.lifecycle;
    let key = TemplateKey {
        view: snapshot.view,
        commit: snapshot.commit,
        env: lifecycle.template_env()?.key(),
    };
    if lifecycle.templates().get(&key)?.is_some() {
        return Ok(false);
    }
    let _turn = agent.background().bakes.enter();
    // The bake this one waited for may have been of the same snapshot.
    if lifecycle.templates().get(&key)?.is_some() {
        return Ok(false);
    }
    if agent.is_shutting_down() {
        return Err(AgentError::ShuttingDown);
    }
    // A bake mounts a worktree of its own making: not on a volume that
    // was detached, which its owner may be about to unmount.
    if agent.is_detached() {
        return Err(AgentError::Detached);
    }
    let started = Instant::now();
    let mut timed = Vec::new();
    let result = bake_steps(agent, snapshot, root_tree, &key, &mut timed);
    let counter = match &result {
        Ok(()) => Counter::TemplateBakes,
        Err(_) => Counter::TemplateBakeFailures,
    };
    deps.counters.inc(counter);
    let mut event =
        Event::ok(PROCESS, op::TEMPLATE_BAKE, deps.clock.realtime_ns(), elapsed_ns(started));
    event.commit = Some(snapshot.commit.to_string());
    event.steps = timed;
    event.counters.insert(counter.name().to_owned(), 1);
    event.fields.insert("view".to_owned(), snapshot.view.to_string().into());
    match &result {
        Ok(()) => deps.events.emit(&event),
        Err(error) => deps.events.emit(&event.failed(error)),
    }
    result?;
    // Retention: the live commits and the most recently used others.
    // A prune that fails leaves files that the next bake prunes.
    if let Ok(live) = crate::reaper::live_commits(agent) {
        let commits: Vec<Oid> = live.iter().map(|live| live.commit).collect();
        let _ = lifecycle.templates().prune(&commits);
    }
    Ok(true)
}

/// Remove the template worktrees an agent left that stopped during a
/// bake. Called once at start, after recovery and before the background
/// threads. Returns how many were removed.
pub fn discard_leftovers(agent: &Agent) -> Result<u32, AgentError> {
    let mut removed = 0;
    for record in agent.deps().lifecycle.list()? {
        if is_template(&record) || mark_path(agent, record.id).exists() {
            // One that is under removal already is the reap queue's.
            if discard(agent, record.id).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
