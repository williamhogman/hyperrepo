//! Crawls: `rg` and `find` over a tree, warm, first and fresh, and the
//! fetches a crawl can cause.
//!
//! A crawl is `rg -l TODO` or `find . -type f` with the tree as the
//! working directory and its output discarded. A warm count is a fixed
//! point: the crawl repeats until two passes in a row send the same
//! number of daemon requests, and that number is the result
//! (B-WARM-DAEMON-ROUNDTRIPS). A subject without a daemon has no count;
//! its time is still the control of the others.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use super::{ROUNDTRIPS, Recorder, Rig, Scope, kv};
use crate::BenchError;
use crate::measure::{self, millis};
use crate::result::Arm;
use crate::subject::{Prefetch, Subject};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Rg,
    Find,
}

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Tool::Rg => "rg",
            Tool::Find => "find",
        }
    }
}

impl Rig {
    /// One crawl of `dir`. `threads` is ripgrep's `-j`; `None` leaves
    /// its default. `find` has one thread.
    fn crawl(&self, tool: Tool, dir: &Path, threads: Option<u32>) -> Result<Duration, BenchError> {
        let mut command = match tool {
            Tool::Rg => {
                let mut command = Command::new(&self.tools.rg);
                if let Some(threads) = threads {
                    command.arg(format!("-j{threads}"));
                }
                command.args(["-l", "TODO"]);
                command
            }
            Tool::Find => {
                let mut command = Command::new(&self.tools.find);
                command.args([".", "-type", "f"]);
                command
            }
        };
        command.current_dir(dir).stdout(Stdio::null());
        let ran = measure::run(&mut command)?;
        // ripgrep exits 1 when nothing matches: a crawl all the same.
        let fine = matches!(
            (tool, ran.output.status.code()),
            (Tool::Rg, Some(0 | 1)) | (Tool::Find, Some(0))
        );
        if fine {
            Ok(ran.wall)
        } else {
            Err(BenchError::Tool { tool: measure::display(&command), detail: ran.failure() })
        }
    }

    /// One crawl with the daemon requests it caused.
    fn counted_crawl(
        &self,
        subject: &dyn Subject,
        tool: Tool,
        dir: &Path,
        threads: Option<u32>,
    ) -> Result<(Duration, Option<u64>), BenchError> {
        let before = subject.counters()?;
        let wall = self.crawl(tool, dir, threads)?;
        let after = subject.counters()?;
        let sent = match (&before, &after) {
            (Some(before), Some(after)) => after.since(before, ROUNDTRIPS),
            _ => None,
        };
        Ok((wall, sent))
    }
}

/// A tree crawled until it is warm.
#[derive(Debug)]
struct Warm {
    /// Daemon requests of the last pass. `None`: no daemon, or it does
    /// not export the counter.
    roundtrips: Option<u64>,
    /// Passes made to get there.
    passes: u32,
    /// Whether two passes in a row sent the same count.
    fixed_point: bool,
    /// Timed passes after that, in milliseconds.
    samples_ms: Vec<f64>,
}

/// Crawl `dir` with `counted` threads until two passes send equal
/// counts, then time `timed` passes with `threads`.
fn warm(
    rig: &Rig,
    subject: &dyn Subject,
    tool: Tool,
    dir: &Path,
    counted: Option<u32>,
    threads: Option<u32>,
    timed: u32,
) -> Result<Warm, BenchError> {
    let cap = rig.params.fixed_point_passes.max(2);
    let mut warm = Warm { roundtrips: None, passes: 0, fixed_point: false, samples_ms: Vec::new() };
    while warm.passes < cap {
        let (_, sent) = rig.counted_crawl(subject, tool, dir, counted)?;
        warm.passes += 1;
        let Some(sent) = sent else {
            // Nothing to compare: one pass warms the caches.
            warm.roundtrips = None;
            break;
        };
        if warm.roundtrips == Some(sent) {
            warm.fixed_point = true;
            break;
        }
        warm.roundtrips = Some(sent);
    }
    for _ in 0..timed {
        warm.samples_ms.push(millis(rig.crawl(tool, dir, threads)?));
    }
    Ok(warm)
}

/// Crawl a tree until it is warm, without timing it.
pub(super) fn warm_tree(rig: &Rig, subject: &dyn Subject, dir: &Path) -> Result<(), BenchError> {
    warm(rig, subject, Tool::Rg, dir, None, None, 0).map(|_| ())
}

/// Record a warm crawl: its count where there is one (counted with one
/// thread, as the budgets define it), its time with the tool's default
/// threads, and that time's ratio to the plain control.
///
/// The count of a crawl that never sent the same number twice in a row
/// is not the budget's number: it is recorded under another name, so
/// that a budget that reads `snapfs.roundtrips` has no result and fails.
fn record_warm(rec: &mut Recorder<'_>, subject: &dyn Subject, warm: &Warm, tool: Tool, on: &str) {
    if let Some(roundtrips) = warm.roundtrips {
        let counted =
            [kv("tool", tool.name()), kv("on", on), kv("threads", 1), kv("passes", warm.passes)];
        let metric =
            if warm.fixed_point { ROUNDTRIPS } else { "snapfs.roundtrips.not_at_fixed_point" };
        rec.counter(subject, metric, roundtrips, "requests", &counted);
    }
    let conditions = [kv("tool", tool.name()), kv("on", on), kv("threads", "default")];
    let key = format!("warm:{}", tool.name());
    let median = rec.latency(subject, "crawl.wall_ms", &warm.samples_ms, &key, &[], &conditions);
    rec.ratio(subject, "crawl.warm.ratio", median, &key, &conditions);
}

/// Warm crawls of the snapshot directory itself, where the subject has
/// one, else of the worktree.
fn snap_warm(rig: &Rig, rec: &mut Recorder<'_>, tool: Tool) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&rig.commit)?.worktree;
        let (dir, on) = match subject.snapshot_dir(&worktree) {
            Some(dir) => (dir, "snapshot"),
            None => (worktree.path.clone(), "worktree"),
        };
        let warm = warm(rig, subject, tool, &dir, Some(1), None, rig.params.crawl_samples)?;
        record_warm(rec, subject, &warm, tool, on);
        scope.clear()?;
    }
    Ok(())
}

/// Warm crawls of a worktree.
fn worktree_warm(rig: &Rig, rec: &mut Recorder<'_>, tool: Tool) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&rig.commit)?.worktree;
        let samples = rig.params.crawl_samples;
        let warm = warm(rig, subject, tool, &worktree.path, Some(1), None, samples)?;
        record_warm(rec, subject, &warm, tool, "worktree");
        scope.clear()?;
    }
    Ok(())
}

pub(super) fn snap_rg_warm(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    snap_warm(rig, rec, Tool::Rg)
}

pub(super) fn snap_find_warm(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    snap_warm(rig, rec, Tool::Find)
}

pub(super) fn rg_warm(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    worktree_warm(rig, rec, Tool::Rg)
}

pub(super) fn find_warm(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    worktree_warm(rig, rec, Tool::Find)
}

/// How many new worktrees a first-crawl measurement makes, one after the
/// other, on a subject.
fn fresh_worktrees(subject: &dyn Subject) -> u32 {
    if subject.per_file_create() { 1 } else { 3 }
}

/// The first crawl of a new worktree at a commit another worktree has
/// crawled (B-SECOND-WORKTREE-ROUNDTRIPS).
pub(super) fn second_worktree(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let first = scope.create(&rig.commit)?.worktree;
        warm_tree(rig, subject, &first.path)?;
        let mut samples = Vec::new();
        let mut most = None;
        for _ in 0..fresh_worktrees(subject) {
            let second = scope.create(&rig.commit)?.worktree;
            let (wall, sent) = rig.counted_crawl(subject, Tool::Rg, &second.path, None)?;
            samples.push(millis(wall));
            most = most.max(sent);
            scope.remove(&second.name)?;
        }
        let conditions = [kv("tool", "rg"), kv("worktrees_crawled_before", 1)];
        if let Some(most) = most {
            rec.counter(subject, ROUNDTRIPS, most, "requests", &conditions);
        }
        rec.latency(subject, "crawl.first.wall_ms", &samples, "second", &[], &conditions);
        scope.clear()?;
    }
    Ok(())
}

/// The first `rg -l TODO` in a new worktree at a crawled commit, as a
/// ratio to the warm crawl of the plain control at the same thread
/// count: one worktree at each thread count, then several at once
/// (B-FIRST-CRAWL-NEW-WORKTREE).
pub(super) fn first_crawl(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    let threads = &rig.params.crawl_threads;
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let first = scope.create(&rig.commit)?.worktree;
        if subject.arm() == Arm::PlainExt4 {
            // The denominators: the warm plain crawl at each thread count.
            for count in threads {
                let warm = warm(
                    rig,
                    subject,
                    Tool::Rg,
                    &first.path,
                    Some(*count),
                    Some(*count),
                    rig.params.crawl_samples,
                )?;
                let conditions = [kv("threads", count), kv("state", "warm")];
                let key = format!("first:{count}");
                rec.latency(subject, "crawl.wall_ms", &warm.samples_ms, &key, &[], &conditions);
            }
            scope.clear()?;
            continue;
        }
        // The commit is crawled once; every worktree after is new.
        warm_tree(rig, subject, &first.path)?;
        for count in threads {
            let mut samples = Vec::new();
            for _ in 0..fresh_worktrees(subject) {
                let fresh = scope.create(&rig.commit)?.worktree;
                samples.push(millis(rig.crawl(Tool::Rg, &fresh.path, Some(*count))?));
                scope.remove(&fresh.name)?;
            }
            let conditions = [kv("threads", count), kv("worktrees", 1)];
            let key = format!("first:{count}");
            let median =
                rec.latency(subject, "first_crawl.wall_ms", &samples, &key, &[], &conditions);
            rec.ratio(subject, "first_crawl.ratio", median, &key, &conditions);
        }
        let together = rig.params.parallel_worktrees;
        if let (Some(count), false, true) =
            (threads.first(), subject.per_file_create(), together > 1)
        {
            let fresh = scope.create_many(&rig.commit, together)?;
            let walls: Vec<Result<Duration, BenchError>> = std::thread::scope(|pool| {
                let crawls: Vec<_> = fresh
                    .iter()
                    .map(|created| {
                        let dir = created.worktree.path.as_path();
                        pool.spawn(move || rig.crawl(Tool::Rg, dir, Some(*count)))
                    })
                    .collect();
                crawls
                    .into_iter()
                    .map(|crawl| {
                        crawl.join().unwrap_or_else(|_| {
                            Err(BenchError::Tool {
                                tool: "rg".into(),
                                detail: "a crawl thread panicked".into(),
                            })
                        })
                    })
                    .collect()
            });
            let mut samples = Vec::new();
            for wall in walls {
                samples.push(millis(wall?));
            }
            let conditions = [kv("threads", count), kv("worktrees", together)];
            let key = format!("first:{count}");
            let median =
                rec.latency(subject, "first_crawl.wall_ms", &samples, &key, &[], &conditions);
            rec.ratio(subject, "first_crawl.ratio", median, &key, &conditions);
        }
        scope.clear()?;
    }
    Ok(())
}

/// The commit a workload uses when none was given: `distance`
/// first-parent steps before the reference commit.
fn other_commit(rig: &Rig, given: Option<&String>, distance: u32) -> Result<String, BenchError> {
    match given {
        Some(commit) => rig.resolve(commit),
        None => rig.first_parent(distance),
    }
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// The first `rg -l TODO` at a commit new to the node and not
/// pre-warmed, blobs present (B-FRESH-CRAWL). The plain control is
/// measured right after its checkout and, when the rig allows dropping
/// the machine's caches, cold.
pub(super) fn fresh_crawl(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    let commit = other_commit(rig, rig.params.fresh_commit.as_ref(), 1)?;
    for subject in rig.subjects() {
        let prefetch = Prefetch { blobs: true, prewarm: false, template: false };
        let has_store = subject.prefetch(&commit, prefetch)?.is_some();
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&commit)?.worktree;
        let (wall, sent) = rig.counted_crawl(subject, Tool::Rg, &worktree.path, None)?;
        let conditions = [kv("commit", short(&commit))];
        // A commit new to a node has no kernel entry yet; a checkout
        // that just wrote its files has all of them cached.
        let cold: &[&str] = if has_store { &["dentry"] } else { &[] };
        if let Some(sent) = sent {
            rec.counter(subject, ROUNDTRIPS, sent, "requests", &conditions);
        }
        rec.latency(subject, "fresh_crawl.wall_ms", &[millis(wall)], "fresh", cold, &conditions);
        if subject.arm() == Arm::PlainExt4 && rig.params.drop_caches {
            drop_caches()?;
            let wall = rig.crawl(Tool::Rg, &worktree.path, None)?;
            rec.latency(
                subject,
                "fresh_crawl.wall_ms",
                &[millis(wall)],
                "fresh-cold",
                &["page", "dentry"],
                &conditions,
            );
        }
        scope.clear()?;
    }
    Ok(())
}

/// Write dirty pages out and drop the page cache, dentries and inodes of
/// the whole machine.
fn drop_caches() -> Result<(), BenchError> {
    measure::run_ok(&mut Command::new("sync"))?;
    let path = Path::new("/proc/sys/vm/drop_caches");
    std::fs::write(path, "3\n").map_err(super::io("write", path))
}

/// The first `rg -l TODO` at a pre-warmed commit
/// (B-PREWARMED-CRAWL-ROUNDTRIPS). Only a subject with a node store can
/// pre-warm.
pub(super) fn prewarmed_crawl(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    let commit = other_commit(rig, rig.params.prewarm_commit.as_ref(), 2)?;
    for subject in rig.subjects() {
        let prefetch = Prefetch { blobs: true, prewarm: true, template: true };
        if subject.prefetch(&commit, prefetch)?.is_none() {
            rec.skip(subject, "it has no pre-warm step");
            continue;
        }
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&commit)?.worktree;
        let (_, sent) = rig.counted_crawl(subject, Tool::Rg, &worktree.path, None)?;
        if let Some(sent) = sent {
            rec.counter(subject, ROUNDTRIPS, sent, "requests", &[kv("commit", short(&commit))]);
        }
        scope.clear()?;
    }
    Ok(())
}

/// A cold `rg` at a commit whose trees are on the node and whose blobs
/// are not (B-MISS-REQUESTS).
pub(super) fn miss_crawl(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    let commit = other_commit(rig, rig.params.miss_commit.as_ref(), 3)?;
    for subject in rig.subjects() {
        let prefetch = Prefetch { blobs: false, prewarm: false, template: false };
        if subject.prefetch(&commit, prefetch)?.is_none() {
            rec.skip(subject, "it has no node store whose blobs could be absent");
            continue;
        }
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&commit)?.worktree;
        let before = subject.counters()?;
        rig.crawl(Tool::Rg, &worktree.path, None)?;
        let after = subject.counters()?;
        rec.growth(
            subject,
            before.as_ref(),
            after.as_ref(),
            &["fetch.requests", "fetch.blob.batches", "fetch.blob.count", "fetch.bulk_switches"],
            &[kv("commit", short(&commit))],
        );
        scope.clear()?;
    }
    Ok(())
}

/// Making the reference commit present, blobs included
/// (B-COLD-FETCH-REQUESTS). The store is as the run found it: the
/// result states how many blobs it held, and only a count from an empty
/// store is the budget's.
pub(super) fn cold_fetch(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        let Some(before) = subject.counters()? else {
            rec.skip(subject, "it has no node store to fill");
            continue;
        };
        let prefetch = Prefetch { blobs: true, prewarm: false, template: false };
        let Some(fetched) = subject.prefetch(&rig.commit, prefetch)? else {
            rec.skip(subject, "it has no node store to fill");
            continue;
        };
        let after = subject.counters()?;
        let held = before.gauges.get("store.blobs").map_or("unknown".to_owned(), u64::to_string);
        let conditions = [kv("store_blobs_before", held)];
        rec.growth(
            subject,
            Some(&before),
            after.as_ref(),
            &["fetch.requests", "fetch.tree.calls", "fetch.segment.calls"],
            &conditions,
        );
        rec.counter(
            subject,
            "prefetch.net_requests",
            fetched.net_requests,
            "requests",
            &conditions,
        );
    }
    Ok(())
}
