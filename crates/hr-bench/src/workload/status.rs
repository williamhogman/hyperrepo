//! What git costs in a worktree: status in its forms, status after a
//! long checkout, the checkout itself, the first status after an attach,
//! and the directories a branch switch opens.
//!
//! Counts come from trace2 (`lstat`, content reads, index writes) and
//! from `strace` (directories opened, which trace2 reports only with an
//! untracked cache and never for a hook). A counted run is never a
//! latency sample: the timed runs are separate and untraced.

use std::path::Path;
use std::time::Duration;

use super::{Recorder, Rig, Scope, Traced, kv};
use crate::BenchError;
use crate::measure::{self, millis};
use crate::subject::Subject;

/// Stock git treats an index entry whose mtime is not older than the
/// index file as possibly changed, reads its content, and rewrites the
/// index. A status one clock second after the last write settles that,
/// as it does in any worktree a second after it was made.
const RACY_SECOND: Duration = Duration::from_millis(1100);

fn settle(rig: &Rig, worktree: &Path) -> Result<(), BenchError> {
    std::thread::sleep(RACY_SECOND);
    rig.status(worktree).map(|_| ())
}

/// Record what one traced git command counted.
fn record_counts(
    rec: &mut Recorder<'_>,
    subject: &dyn Subject,
    traced: &Traced,
    conditions: &[(&'static str, String)],
) {
    rec.counter(subject, "git.status.lstat", traced.lstat, "lstat calls", conditions);
    rec.counter(
        subject,
        "git.status.content_reads",
        traced.content_reads,
        "content reads",
        conditions,
    );
    rec.counter(
        subject,
        "git.status.index_writes",
        traced.index_writes,
        "index writes",
        conditions,
    );
    if let Some(opendir) = traced.opendir {
        rec.counter(subject, "git.status.opendir", opendir, "opendir calls", conditions);
    }
}

/// Timed, untraced runs of one git command, in milliseconds.
fn timed(rig: &Rig, worktree: &Path, args: &[&str]) -> Result<Vec<f64>, BenchError> {
    let mut walls = Vec::new();
    for _ in 0..rig.params.status_samples.max(1) {
        let ran = measure::run(rig.git(worktree).args(args))?;
        // `git diff --quiet` answers with its exit status.
        if !matches!(ran.output.status.code(), Some(0 | 1)) {
            return Err(BenchError::Tool {
                tool: format!("git {}", args.join(" ")),
                detail: ran.failure(),
            });
        }
        walls.push(millis(ran.wall));
    }
    Ok(walls)
}

const PORCELAIN: [&str; 2] = ["status", "--porcelain"];

/// `git status --porcelain` in a clean worktree: the first one after
/// creation, and one after the worktree has settled (B-STATUS-LSTAT,
/// B-STATUS-CLEAN-WRITES, INV-NO-CONTENT-READS).
pub(super) fn status_clean(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&rig.commit)?.worktree;
        let first = rig.traced(&worktree.path, &PORCELAIN, true)?;
        record_counts(rec, subject, &first, &[kv("phase", "first")]);
        settle(rig, &worktree.path)?;
        let settled = rig.traced(&worktree.path, &PORCELAIN, true)?;
        record_counts(rec, subject, &settled, &[kv("phase", "settled")]);
        let walls = timed(rig, &worktree.path, &PORCELAIN)?;
        rec.latency(subject, "status.wall_ms", &walls, "status", &[], &[kv("phase", "settled")]);
        scope.clear()?;
    }
    Ok(())
}

/// The forms of status, each counted once and timed.
const FORMS: [(&str, &[&str]); 5] = [
    ("porcelain", &PORCELAIN),
    ("uno", &["status", "--porcelain", "-uno"]),
    ("v2-branch", &["status", "--porcelain=v2", "--branch"]),
    ("untracked-cache", &["-c", "core.untrackedCache=true", "status", "--porcelain"]),
    ("diff-quiet", &["diff", "--quiet"]),
];

/// The forms of status an agent runs, in one settled clean worktree.
pub(super) fn status_forms(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&rig.commit)?.worktree;
        settle(rig, &worktree.path)?;
        for (form, args) in FORMS {
            // The first run of a form may write what later runs read:
            // the untracked cache is built once.
            measure::run(rig.git(&worktree.path).args(args))?;
            let conditions = [kv("form", form)];
            let counted = rig.traced(&worktree.path, args, true)?;
            record_counts(rec, subject, &counted, &conditions);
            let walls = timed(rig, &worktree.path, args)?;
            let key = format!("form:{form}");
            rec.latency(subject, "status.form.wall_ms", &walls, &key, &[], &conditions);
        }
        scope.clear()?;
    }
    Ok(())
}

/// Stock `git checkout --detach` to a commit, required to succeed.
fn checkout(rig: &Rig, worktree: &Path, commit: &str) -> Result<Duration, BenchError> {
    Ok(rig.git_ok(worktree, &["checkout", "-q", "--detach", commit])?.wall)
}

/// Fail unless the worktree is clean: a checkout that leaves a dirty
/// tree is a wrong result, not a slow one (R-PERF-CORRECTNESS-FIRST).
fn require_clean(rig: &Rig, subject: &dyn Subject, worktree: &Path) -> Result<(), BenchError> {
    let printed = rig.status(worktree)?;
    if printed.is_empty() {
        return Ok(());
    }
    Err(BenchError::Subject {
        subject: subject.label().to_owned(),
        step: "checkout",
        detail: format!(
            "the worktree is not clean after a stock checkout: {} paths, first {}",
            printed.lines().count(),
            printed.lines().next().unwrap_or_default()
        ),
    })
}

/// Status after a checkout across many commits (B-STATUS-AGED): on
/// hyperrepo every path the checkout touched is in the seen set.
pub(super) fn status_aged(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    let distance = rig.params.aged_distance;
    let target = rig.first_parent(distance)?;
    let changed = rig.changed_paths(&rig.commit, &target)?;
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&rig.commit)?.worktree;
        checkout(rig, &worktree.path, &target)?;
        settle(rig, &worktree.path)?;
        require_clean(rig, subject, &worktree.path)?;
        let conditions = [kv("distance", distance), kv("changed_paths", changed)];
        let counted = rig.traced(&worktree.path, &PORCELAIN, true)?;
        record_counts(rec, subject, &counted, &conditions);
        let walls = timed(rig, &worktree.path, &PORCELAIN)?;
        rec.latency(subject, "status.wall_ms", &walls, "aged", &[], &conditions);
        scope.clear()?;
    }
    Ok(())
}

/// Stock `git checkout --detach` across first-parent distances. A
/// subject whose creation is constant time gets a new worktree for every
/// sample; one whose creation writes every file reuses one and checks
/// out back in between.
pub(super) fn checkout_distance(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    for distance in &rig.params.distances {
        let target = rig.first_parent(*distance)?;
        let changed = rig.changed_paths(&rig.commit, &target)?;
        for subject in rig.subjects() {
            let mut scope = Scope::new(rig, subject);
            let reuse = subject.per_file_create();
            let mut walls = Vec::new();
            let mut held = None;
            for _ in 0..rig.params.costly_samples.max(1) {
                let worktree = match held.take() {
                    Some(worktree) => worktree,
                    None => scope.create(&rig.commit)?.worktree,
                };
                walls.push(millis(checkout(rig, &worktree.path, &target)?));
                require_clean(rig, subject, &worktree.path)?;
                if reuse {
                    checkout(rig, &worktree.path, &rig.commit)?;
                    held = Some(worktree);
                } else {
                    scope.remove(&worktree.name)?;
                }
            }
            let conditions = [
                kv("distance", distance),
                kv("changed_paths", changed),
                kv("new_worktree_per_sample", !reuse),
            ];
            let key = format!("checkout:{distance}");
            rec.latency(subject, "checkout.wall_ms", &walls, &key, &[], &conditions);
            scope.clear()?;
        }
    }
    Ok(())
}

/// The first status after an attach with files that were edited in
/// place and added (B-ATTACH-CONTENT-READS): at most one content read
/// for each such file. A subject without a mount is measured without the
/// remount, and its result says so.
pub(super) fn attach_status(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&rig.commit)?.worktree;
        let files = rig.tracked_files(&worktree.path, rig.params.edits)?;
        for file in &files {
            super::files::append(&worktree.path.join(file))?;
        }
        // The index is written a second after the edits, so that no
        // entry is racily clean and the status before the attach reads
        // nothing.
        std::thread::sleep(RACY_SECOND);
        let mut add = rig.git(&worktree.path);
        add.args(["add", "--"]).args(&files);
        measure::run_ok(&mut add)?;
        let before = rig.traced(&worktree.path, &PORCELAIN, false)?;
        let remounted = subject.remount()?;
        let after = rig.traced(&worktree.path, &PORCELAIN, false)?;
        let edited = files.len() as u64;
        let conditions = [kv("copied_up", edited), kv("remounted", remounted)];
        rec.counter(
            subject,
            "attach.content_reads.before",
            before.content_reads,
            "content reads",
            &conditions,
        );
        rec.counter(
            subject,
            "git.status.content_reads",
            after.content_reads,
            "content reads",
            &conditions,
        );
        rec.counter(subject, "git.status.lstat", after.lstat, "lstat calls", &conditions);
        rec.counter(
            subject,
            "attach.content_reads.excess",
            after.content_reads.saturating_sub(edited),
            "content reads",
            &conditions,
        );
        scope.clear()?;
    }
    Ok(())
}

/// The directories `git switch -c` opens in the worktree, hooks
/// included (B-GIT-OPENDIR).
pub(super) fn git_opendir(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&rig.commit)?.worktree;
        let branch = format!("hr-bench/{}", worktree.name);
        let mut switch = rig.git(&worktree.path);
        switch.args(["switch", "-q", "-c", &branch]);
        let (ran, opened) = rig.strace().opendirs(&switch, &worktree.path)?;
        if !ran.output.status.success() {
            return Err(BenchError::Tool {
                tool: measure::display(&switch),
                detail: ran.failure(),
            });
        }
        rec.counter(subject, "git.switch.opendir", opened, "opendir calls", &[]);
        // The branch is the harness's: it goes with the worktree.
        checkout(rig, &worktree.path, &rig.commit)?;
        rig.git_ok(&worktree.path, &["branch", "-q", "-D", &branch])?;
        scope.clear()?;
    }
    Ok(())
}
