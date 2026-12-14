//! Creation: its latency alone and at once, its system calls, readiness
//! level R0, and creation on a dense node.

use std::time::Instant;

use super::{Recorder, Rig, Scope, kv};
use crate::BenchError;
use crate::measure::millis;
use crate::subject::{Created, Subject};

/// How many creations a latency is taken from on a subject.
fn samples(rig: &Rig, subject: &dyn Subject) -> u32 {
    let wanted =
        if subject.per_file_create() { rig.params.costly_samples } else { rig.params.samples };
    wanted.max(1)
}

/// The share of creations whose index came from a template, as a
/// condition. Empty for a subject that does not report it.
fn template_hits(created: &[Created]) -> Option<(&'static str, String)> {
    let reported: Vec<bool> = created.iter().filter_map(|created| created.template_hit).collect();
    if reported.is_empty() {
        return None;
    }
    let hits = reported.iter().filter(|hit| **hit).count();
    Some(kv("template_hits", format!("{hits}/{}", reported.len())))
}

/// Creation, detached HEAD, alone and several at once (B-CREATE-WARM),
/// and the network requests it made (B-CREATE-NET-RPCS). A subject whose
/// creation writes every file is measured alone only: its median is the
/// control of every other result.
pub(super) fn create_warm(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    let entries = rig.entries()?;
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let levels: &[u32] =
            if subject.per_file_create() { &[1] } else { rig.params.concurrency.as_slice() };
        let before = subject.counters()?;
        let mut reported_requests = None;
        for level in levels.iter().copied().filter(|level| *level > 0) {
            let rounds = samples(rig, subject).div_ceil(level);
            let mut all = Vec::new();
            for _ in 0..rounds {
                let made = if level == 1 {
                    vec![scope.create(&rig.commit)?]
                } else {
                    scope.create_many(&rig.commit, level)?
                };
                scope.clear()?;
                all.extend(made);
            }
            let walls: Vec<f64> = all.iter().map(|created| millis(created.wall)).collect();
            let mut conditions = vec![kv("concurrency", level), kv("entries", entries)];
            conditions.extend(template_hits(&all));
            rec.latency(subject, "create.wall_ms", &walls, "create", &[], &conditions);
            for created in &all {
                if let Some(requests) = created.net_requests {
                    reported_requests = Some(reported_requests.unwrap_or(0) + requests);
                }
            }
        }
        let after = subject.counters()?;
        let conditions = [kv("entries", entries)];
        rec.growth(
            subject,
            before.as_ref(),
            after.as_ref(),
            &[
                "create.net_requests",
                "create.stamp_waits",
                "create.template.misses",
                "create.failed",
            ],
            &conditions,
        );
        if let Some(requests) = reported_requests {
            // What the replies said, beside what the counter grew by.
            rec.counter(subject, "create.reply.net_requests", requests, "requests", &conditions);
        }
    }
    Ok(())
}

/// The system calls of one creation at commits whose trees differ in
/// size: all of them, those that act on the file system, and the spread
/// between the largest and the smallest file-system count
/// (B-CREATE-PERFILE-OPS: the counts must be equal). Scheduling and
/// memory calls vary from run to run in any threaded process, so the
/// spread is taken over the file-system calls, which is where per-file
/// work shows. Without at least two sizes there is no spread, and the
/// budget has no result.
pub(super) fn create_syscalls(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    let mut sizes = rig.params.size_commits.clone();
    if sizes.is_empty() {
        sizes.push(("reference".to_owned(), rig.commit.clone()));
    }
    let mut trees = Vec::new();
    for (label, revision) in &sizes {
        let commit = rig.resolve(revision)?;
        let entries = rig.entries_of(&commit)?;
        trees.push((label, commit, entries));
    }
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let mut on_files = Vec::new();
        for (label, commit, entries) in &trees {
            let (_, counts) = scope.create_traced(commit)?;
            scope.clear()?;
            let conditions = [kv("size", label), kv("entries", entries)];
            rec.counter(subject, "create.syscalls", counts.total(), "system calls", &conditions);
            let file_system = counts.file_system();
            rec.counter(subject, "create.syscalls.fs", file_system, "system calls", &conditions);
            on_files.push(file_system);
        }
        if let (true, Some(most), Some(least)) =
            (on_files.len() >= 2, on_files.iter().max(), on_files.iter().min())
        {
            let conditions = [kv("sizes", on_files.len())];
            let spread = most - least;
            rec.counter(subject, "create.syscalls.spread", spread, "system calls", &conditions);
        }
    }
    Ok(())
}

/// How many times status may run before a new worktree must be clean.
const R0_STATUS_RUNS: u32 = 5;

/// Readiness level R0: from the create request until
/// `git status --porcelain` prints nothing (B-R0).
pub(super) fn r0(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    let entries = rig.entries()?;
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let mut walls = Vec::new();
        let mut most_runs = 0;
        for _ in 0..samples(rig, subject) {
            let started = Instant::now();
            let worktree = scope.create(&rig.commit)?.worktree;
            let mut runs = 0;
            loop {
                runs += 1;
                let printed = rig.status(&worktree.path)?;
                if printed.is_empty() {
                    break;
                }
                if runs == R0_STATUS_RUNS {
                    return Err(BenchError::Subject {
                        subject: subject.label().to_owned(),
                        step: "r0",
                        detail: format!(
                            "a new worktree is not clean after {runs} runs of status: {}",
                            printed.lines().next().unwrap_or_default()
                        ),
                    });
                }
            }
            walls.push(millis(started.elapsed()));
            most_runs = most_runs.max(runs);
            scope.remove(&worktree.name)?;
        }
        let conditions = [kv("entries", entries)];
        rec.latency(subject, "r0.wall_ms", &walls, "r0", &[], &conditions);
        rec.counter(subject, "r0.status_runs", u64::from(most_runs), "runs", &conditions);
    }
    Ok(())
}

/// Creations at once on a node that already holds many worktrees
/// (B-DENSITY-150). A subject whose creation writes every file cannot
/// hold that many on the rig's disk: it is measured alone with nothing
/// live, and its result says so.
pub(super) fn density(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let (live, burst) = if subject.per_file_create() {
            (0, 1)
        } else {
            (rig.params.density_live, rig.params.density_burst.max(1))
        };
        // The live worktrees are made a few at a time: their creation
        // is not what is measured.
        let mut made = 0;
        while made < live {
            let batch = (live - made).min(10);
            scope.create_many(&rig.commit, batch)?;
            made += batch;
        }
        let mut walls = Vec::new();
        let rounds = if subject.per_file_create() { samples(rig, subject) } else { 1 };
        for _ in 0..rounds {
            let burst_made = scope.create_many(&rig.commit, burst)?;
            walls.extend(burst_made.iter().map(|created| millis(created.wall)));
            for created in &burst_made {
                scope.remove(&created.worktree.name)?;
            }
        }
        let conditions = [kv("live", live), kv("concurrency", burst)];
        rec.latency(subject, "create.wall_ms", &walls, "density", &[], &conditions);
        scope.clear()?;
    }
    Ok(())
}
