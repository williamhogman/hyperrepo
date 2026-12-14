//! The oracle against itself: a plain stock checkout as the subject must
//! never diverge from the plain stock checkout that is the reference.
//!
//! These tests have to be reliably green. A failure here means either stock
//! git is not deterministic under the pinned environment, or the oracle
//! treats the twins differently. Both are defects to fix at the root.

// Test helpers outside `#[test]` functions unwrap and panic like tests do.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;

use common::{Bench, PLAIN, REMOVE, assert_work_directory_empty, mutated};
use hr_oracle::coverage::Coverage;
use hr_oracle::faulty::Fault;
use hr_oracle::generator::Profile;
use hr_oracle::ops::{Content, GitOp, Op, ResetMode};
use hr_oracle::provider::{CommandSpec, SubjectSpec};
use hr_oracle::replay::ReplayFile;
use hr_oracle::runner::{ContentPolicy, IndexStat, Plan, RunResult, run};

fn expect_no_divergence(result: &RunResult, what: &str) {
    if let Some(d) = &result.divergence {
        panic!(
            "{what} diverged at step {} op {:?}\n{} (also {:?}): {}",
            d.step, d.op, d.record, d.also, d.detail
        );
    }
}

fn run_plain(bench: &Bench, name: &str, seed: u64, steps: u64, profile: Profile) -> RunResult {
    let cfg = bench.config(name, SubjectSpec::Plain);
    let result = run(&cfg, Plan::Generate { seed, steps, profile }).expect("run");
    expect_no_divergence(&result, &format!("plain versus plain, seed {seed}, {}", profile.name()));
    assert_eq!(result.ops.len() as u64, steps);
    assert_eq!(result.digests.len() as u64, steps + 1);
    assert_eq!(result.full_observations, steps + 1);
    assert_eq!(result.outcome_comparisons, steps);
    assert_work_directory_empty(&cfg.workdir);
    result
}

/// Operation kinds and how often the mixed-profile runs together must have
/// applied each WITHOUT it failing in the reference twin. An operation that
/// only ever fails exercises nothing, so "applied at least once" is not
/// enough. Each number is a third of what the four seeds below give
/// [measured: `hr-oracle run --seed 1..4 --steps 250 --json` on the test
/// fixture, 2026-11-19], to leave room for a change in the generator. A
/// kind falling below its number means the generator stopped reaching a
/// state, which is a defect to fix there, not here.
const MINIMUM_SUCCESSES: &[(&str, u64)] = &[
    ("append", 9),
    ("chmod", 7),
    ("copy_preserve", 5),
    ("create", 33),
    ("delete", 14),
    ("dir_to_file", 2),
    ("file_to_dir", 1),
    ("git_add", 24),
    ("git_add_all", 9),
    ("git_add_update", 4),
    ("git_checkout_detached", 3),
    ("git_checkout_new_branch", 3),
    ("git_checkout_path", 3),
    ("git_cherry_pick", 3),
    ("git_clean", 3),
    ("git_commit", 14),
    ("git_commit_all", 5),
    ("git_commit_amend", 1),
    ("git_merge", 3),
    ("git_mv", 7),
    ("git_rebase", 1),
    ("git_rebase_abort", 1),
    ("git_reset", 7),
    ("git_restore_staged", 4),
    ("git_revert", 3),
    ("git_revert_continue", 1),
    ("git_rm", 7),
    ("git_stash_drop", 1),
    ("git_stash_pop", 1),
    ("git_stash_push", 5),
    ("git_status", 14),
    ("git_switch", 7),
    ("git_tag", 2),
    ("git_update_index_refresh", 1),
    ("git_write_tree", 2),
    ("handle_close", 1),
    ("handle_open", 3),
    ("handle_write", 1),
    ("hard_link", 3),
    ("mkdir", 4),
    ("mmap_write", 3),
    ("overwrite", 28),
    ("rename_dir", 2),
    ("rename_file", 5),
    ("rename_over", 1),
    ("replace_with_file", 2),
    ("replace_with_symlink", 1),
    ("retarget_symlink", 1),
    ("rewrite_same_size", 9),
    ("rmdir", 2),
    ("symlink", 3),
    ("touch", 3),
    ("truncate", 1),
    ("write_text", 5),
];

/// Kinds the mixed runs reach fewer than three times, if at all. The
/// hand-written sequence below exercises each of them for certain.
const CONCLUDED_BY_HAND: &[&str] = &[
    "git_stash_apply",
    "git_rebase_skip",
    "git_rebase_continue",
    "git_cherry_pick_continue",
    "git_cherry_pick_abort",
    "git_cherry_pick_skip",
    "git_commit_allow_empty",
    "git_revert_abort",
    "git_revert_skip",
    "git_merge_abort",
];

/// How history operations must have ended, at least this often: a pass that
/// never saw a conflict says nothing about conflicts.
const MINIMUM_OUTCOMES: &[(&str, u64)] = &[
    ("cherry-pick:clean", 3),
    ("merge:conflict", 4),
    ("merge:merge-commit", 2),
    ("rebase-continue:conflict", 1),
    ("rebase:clean", 1),
    ("rebase:conflict", 2),
    ("revert-continue:ok", 1),
    ("revert:clean", 3),
    ("revert:conflict", 1),
    ("stash-apply:conflict", 1),
    ("stash-pop:clean", 1),
    ("stash-pop:conflict", 2),
];

#[test]
fn plain_versus_plain_never_diverges_and_covers_the_vocabulary() {
    let bench = Bench::new();
    let seeds: [u64; 4] = [1, 2, 3, 4];
    let results: Vec<RunResult> = std::thread::scope(|scope| {
        let handles: Vec<_> = seeds
            .iter()
            .map(|seed| {
                let bench = &bench;
                scope.spawn(move || {
                    run_plain(bench, &format!("all-{seed}"), *seed, 250, Profile::All)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("run thread")).collect()
    });

    let mut coverage = Coverage::default();
    for result in &results {
        coverage.absorb(&result.coverage);
    }
    let table = coverage.render();
    let short: Vec<String> = MINIMUM_SUCCESSES
        .iter()
        .filter(|(kind, minimum)| coverage.succeeded(kind) < *minimum)
        .map(|(kind, minimum)| format!("{kind}: {} of {minimum}", coverage.succeeded(kind)))
        .chain(
            MINIMUM_OUTCOMES
                .iter()
                .filter(|(tag, minimum)| coverage.outcome(tag) < *minimum)
                .map(|(tag, minimum)| format!("{tag}: {} of {minimum}", coverage.outcome(tag))),
        )
        .collect();
    assert!(short.is_empty(), "exercised too rarely: {short:#?}\n{table}");

    // A kind that was applied and has no minimum above is one generation
    // reaches too rarely to count on. Each of those is concluded for certain
    // by `every_conclusion_of_a_history_operation_is_exercised`; anything
    // else showing up here unlisted is a gap to decide about.
    let unlisted: Vec<&String> = coverage
        .kinds
        .keys()
        .filter(|kind| MINIMUM_SUCCESSES.iter().all(|(listed, _)| listed != kind))
        .collect();
    assert!(
        unlisted.iter().all(|kind| CONCLUDED_BY_HAND.contains(&kind.as_str())),
        "{unlisted:?}
{table}"
    );
}

/// Every way a history operation can be concluded, in one hand-written
/// sequence: generation reaches some of these states only a few times in a
/// thousand steps, and a state reached once by luck is not coverage. Each
/// conclusion must succeed in the reference twin, and the twins must agree
/// at every step on the way.
#[test]
fn every_conclusion_of_a_history_operation_is_exercised() {
    const CONFLICT: &str = "shared/conflict.txt";
    const CLEAN: &str = "shared/clean-main.txt";
    let git = Op::Git;
    let rewrite = |path: &str, seed: u64| Op::Overwrite {
        path: path.into(),
        content: Content::text(seed, 200),
    };
    let add = |path: &str| Op::Git(GitOp::Add { path: path.into() });
    let checkout = |path: &str| Op::Git(GitOp::CheckoutPath { path: path.into() });
    let reset_to = |rev: &str| Op::Git(GitOp::Reset { mode: ResetMode::Hard, rev: rev.into() });
    let rebase = || Op::Git(GitOp::Rebase { upstream: "feature/conflict".into() });
    let pick = |rev: &str| Op::Git(GitOp::CherryPick { rev: rev.into() });
    let revert = || Op::Git(GitOp::Revert { rev: "HEAD~1".into() });
    let merge = || Op::Git(GitOp::Merge { branch: "feature/conflict".into() });
    let ops = vec![
        // A stash that applies cleanly, twice: apply keeps it, pop drops it.
        rewrite(CLEAN, 1),
        git(GitOp::StashPush { include_untracked: false }),
        git(GitOp::StashApply),
        checkout(CLEAN),
        git(GitOp::StashPop),
        checkout(CLEAN),
        rewrite(CLEAN, 6),
        git(GitOp::StashPush { include_untracked: true }),
        git(GitOp::StashDrop),
        // A rebase that stops on a conflict: skip the commit, and the rest
        // applies.
        rebase(),
        git(GitOp::RebaseSkip),
        reset_to("ORIG_HEAD"),
        // The same rebase: resolve and continue.
        rebase(),
        rewrite(CONFLICT, 2),
        add(CONFLICT),
        git(GitOp::RebaseContinue),
        reset_to("ORIG_HEAD"),
        // And abort.
        rebase(),
        git(GitOp::RebaseAbort),
        // A cherry-pick that conflicts: resolve and continue, abort, skip.
        pick("feature/conflict~1"),
        rewrite(CONFLICT, 3),
        add(CONFLICT),
        git(GitOp::CherryPickContinue),
        reset_to("HEAD~1"),
        pick("feature/conflict~1"),
        git(GitOp::CherryPickAbort),
        pick("feature/conflict~1"),
        git(GitOp::CherryPickSkip),
        // A cherry-pick that turns out empty, concluded by an empty commit.
        pick("feature/ff~1"),
        pick("feature/ff~1"),
        git(GitOp::CommitAllowEmpty { message: "empty".into() }),
        // A revert that conflicts: two rewrites of one file, the first
        // reverted. Abort, skip, then resolve and continue.
        rewrite(CLEAN, 4),
        git(GitOp::CommitAll { message: "first".into() }),
        rewrite(CLEAN, 5),
        git(GitOp::CommitAll { message: "second".into() }),
        revert(),
        git(GitOp::RevertAbort),
        revert(),
        git(GitOp::RevertSkip),
        revert(),
        add(CLEAN),
        git(GitOp::RevertContinue),
        // A merge that conflicts: abort, then resolve, commit and amend.
        merge(),
        git(GitOp::MergeAbort),
        merge(),
        add(CONFLICT),
        git(GitOp::Commit { message: "merged".into() }),
        git(GitOp::CommitAmend { message: "merged, amended".into() }),
        git(GitOp::Status),
    ];

    let bench = Bench::new();
    let cfg = bench.config("conclusions", SubjectSpec::Plain);
    let result = run(&cfg, Plan::Replay(&ops)).expect("run");
    expect_no_divergence(&result, "conclusions");
    assert_work_directory_empty(&cfg.workdir);

    let coverage = &result.coverage;
    let table = coverage.render();
    for kind in [
        "git_stash_apply",
        "git_stash_pop",
        "git_stash_drop",
        "git_rebase_skip",
        "git_rebase_continue",
        "git_rebase_abort",
        "git_cherry_pick_continue",
        "git_cherry_pick_abort",
        "git_cherry_pick_skip",
        "git_commit_allow_empty",
        "git_revert_abort",
        "git_revert_skip",
        "git_revert_continue",
        "git_merge_abort",
        "git_commit_amend",
    ] {
        assert_eq!(coverage.succeeded(kind), 1, "{kind}\n{table}");
    }
    for (tag, count) in [
        ("stash-apply:clean", 1),
        ("stash-pop:clean", 1),
        ("rebase:conflict", 3),
        ("rebase-skip:ok", 1),
        ("rebase-continue:ok", 1),
        ("cherry-pick:conflict", 3),
        ("cherry-pick:clean", 1),
        ("cherry-pick:refused", 1),
        ("cherry-pick-continue:ok", 1),
        ("revert:conflict", 3),
        ("revert-continue:ok", 1),
        ("merge:conflict", 2),
    ] {
        assert_eq!(coverage.outcome(tag), count, "{tag}\n{table}");
    }
    // Nothing but the operations that are meant to stop did fail.
    let failed: u64 = coverage.kinds.values().map(|s| s.failed).sum();
    assert_eq!(failed, 3 + 3 + 1 + 3 + 2, "{table}");
}

#[test]
fn plain_versus_plain_file_operations_only() {
    let bench = Bench::new();
    let result = run_plain(&bench, "files", 11, 200, Profile::Files);
    assert!(result.coverage.kinds.keys().all(|k| !k.starts_with("git_")));
}

#[test]
fn plain_versus_plain_git_operations_only() {
    let bench = Bench::new();
    let result = run_plain(&bench, "git", 12, 200, Profile::Git);
    assert!(result.coverage.kinds.keys().all(|k| k.starts_with("git_")));
}

#[test]
fn sparse_observation_still_passes_and_compares_the_last_step() {
    let bench = Bench::new();
    let mut cfg = bench.config("sparse", SubjectSpec::Plain);
    cfg.observe_every = 7;
    let result =
        run(&cfg, Plan::Generate { seed: 5, steps: 60, profile: Profile::All }).expect("run");
    expect_no_divergence(&result, "sparse");
    assert_eq!(result.digests.len(), 61);
    // Steps 0, 7, 14, ..., 56 and the last one.
    assert_eq!(result.full_observations, 10);
    assert_eq!(result.outcome_comparisons, 60);
    assert_work_directory_empty(&cfg.workdir);
}

/// The cadence of observations must not change what is generated: the
/// generator's view between observations comes from a probe that takes no
/// lock, and the full observation must not leave the reference in another
/// state than the probe found it in, as far as git's answers go.
#[test]
fn generation_does_not_depend_on_the_observation_cadence() {
    let bench = Bench::new();
    let plan = Plan::Generate { seed: 44, steps: 80, profile: Profile::All };
    let dense = run(&bench.config("dense", SubjectSpec::Plain), plan).expect("dense");
    let mut cfg = bench.config("sparse", SubjectSpec::Plain);
    cfg.observe_every = 9;
    let sparse = run(&cfg, plan).expect("sparse");
    expect_no_divergence(&dense, "dense");
    expect_no_divergence(&sparse, "sparse");
    assert_eq!(dense.ops, sparse.ops);
    assert_eq!(dense.coverage, sparse.coverage);
}

/// Reading files lazily and leaving the settle hook out are run options; a
/// plain subject passes under both, and the last observation still reads
/// everything.
#[test]
fn cold_content_and_no_settle_pass_on_a_plain_subject() {
    let bench = Bench::new();
    let mut cfg = bench.config("cold", SubjectSpec::Plain);
    cfg.content = ContentPolicy::Cold;
    cfg.settle = false;
    let result =
        run(&cfg, Plan::Generate { seed: 6, steps: 80, profile: Profile::All }).expect("run");
    expect_no_divergence(&result, "cold");
    assert_eq!(result.full_observations, 81);
    assert_work_directory_empty(&cfg.workdir);
}

/// Replaying a recorded run must reproduce every observation of the
/// reference twin, byte for byte, twice in a row.
#[test]
fn replay_is_deterministic() {
    let bench = Bench::new();
    let cfg = bench.config("record", SubjectSpec::Plain);
    let recorded =
        run(&cfg, Plan::Generate { seed: 21, steps: 100, profile: Profile::All }).expect("record");
    expect_no_divergence(&recorded, "recording");

    // Through a file, as a user would.
    let file = bench.path("recorded.replay.json");
    ReplayFile::new(&cfg, recorded.ops.clone(), None).save(&file).expect("save");
    let loaded = ReplayFile::load(&file).expect("load");
    assert_eq!(loaded.ops, recorded.ops);

    for round in 0..2 {
        let cfg = bench.config(&format!("replay-{round}"), SubjectSpec::Plain);
        let replayed = run(&cfg, Plan::Replay(&loaded.ops)).expect("replay");
        expect_no_divergence(&replayed, "replay");
        assert_eq!(replayed.ops, recorded.ops);
        let first_difference =
            recorded.digests.iter().zip(&replayed.digests).position(|(a, b)| a != b);
        assert_eq!(
            first_difference, None,
            "replay round {round} first differs from the recording at step {first_difference:?}"
        );
        assert_eq!(replayed.digests.len(), recorded.digests.len());
    }
}

/// The same seed generates the same operations on a fresh pair of twins.
#[test]
fn generation_is_deterministic() {
    let bench = Bench::new();
    let plan = Plan::Generate { seed: 33, steps: 60, profile: Profile::All };
    let a = run(&bench.config("gen-a", SubjectSpec::Plain), plan).expect("first");
    let b = run(&bench.config("gen-b", SubjectSpec::Plain), plan).expect("second");
    assert_eq!(a.ops, b.ops);
    assert_eq!(a.digests, b.digests);
}

/// A provider made of shell commands that does what the plain provider does
/// must pass, its settle hook must run before every observation, its events
/// must be drawn and run on the subject only, and its remove command must
/// run.
#[test]
fn command_provider_plugs_in_through_a_toml_file() {
    let bench = Bench::new();
    let removed_marker = bench.path("removed.marker");
    let spec_file = bench.path("provider.toml");
    let toml = format!(
        r#"
create = '''
set -e
git init -q "$HR_ORACLE_WORKTREE"
cd "$HR_ORACLE_WORKTREE"
git fetch -q --update-head-ok "$HR_ORACLE_SOURCE" '+refs/heads/*:refs/heads/*' '+refs/tags/*:refs/tags/*'
git checkout -q "$HR_ORACLE_COMMIT" --
'''
settle = 'echo settled >> "$SETTLE_LOG"'
remove = 'cp "$SETTLE_LOG" "$KEEP/" 2>/dev/null; cp "$EVENT_LOG" "$KEEP/" 2>/dev/null; rm -rf "$HR_ORACLE_WORKTREE" && touch "$REMOVED_MARKER"'

[env]
# Below a directory only the run knows.
SETTLE_LOG = "${{HR_ORACLE_SCRATCH}}/../settle.log"
EVENT_LOG = "${{HR_ORACLE_SCRATCH}}/event.log"
REMOVED_MARKER = "{}"
KEEP = "{}"

[events]
# What a remount or a cache drop would be for a real provider: something
# that must not change what the worktree shows.
drop-caches = 'echo drop-caches "$PWD" >> "$EVENT_LOG"'
"#,
        removed_marker.display(),
        bench.path("").display(),
    );
    std::fs::write(&spec_file, toml).expect("write spec");

    let subject = SubjectSpec::parse(&format!("command:{}", spec_file.display())).expect("spec");
    assert_eq!(subject.events(), vec!["drop-caches"]);
    let cfg = bench.config("command", subject);
    let result =
        run(&cfg, Plan::Generate { seed: 3, steps: 60, profile: Profile::All }).expect("run");
    expect_no_divergence(&result, "command provider");

    let settles = std::fs::read_to_string(bench.path("settle.log")).expect("settle log");
    assert_eq!(
        settles.lines().count() as u64,
        result.full_observations,
        "settle must run before every observation"
    );
    let events = std::fs::read_to_string(bench.path("event.log")).expect("event log");
    let drawn = result.coverage.kinds.get("subject_event").map_or(0, |s| s.applied);
    assert!(drawn > 0, "no event was drawn in 60 steps");
    assert_eq!(events.lines().count() as u64, drawn, "each event runs once, on the subject");
    assert!(events.lines().all(|l| l.ends_with("/subject/wt")), "{events}");
    assert!(removed_marker.exists(), "remove command did not run");
    assert_work_directory_empty(&cfg.workdir);

    // With the settle hook turned off the same provider still passes, and
    // the hook does not run.
    let _ = std::fs::remove_file(bench.path("settle.log"));
    let mut cfg = cfg;
    cfg.workdir = bench.path("command-no-settle");
    cfg.settle = false;
    let result =
        run(&cfg, Plan::Generate { seed: 3, steps: 20, profile: Profile::All }).expect("run");
    expect_no_divergence(&result, "command provider without settle");
    assert!(!bench.path("settle.log").exists(), "settle ran although it was turned off");
}

/// An event that fails is a broken provider, not a divergence.
#[test]
fn a_failing_event_is_an_error() {
    let bench = Bench::new();
    let subject = SubjectSpec::Command(CommandSpec {
        create: format!("set -e\n{PLAIN}"),
        remove: REMOVE.into(),
        events: BTreeMap::from([(
            "remount".to_owned(),
            "echo cannot remount >&2; exit 5".to_owned(),
        )]),
        ..CommandSpec::default()
    });
    let cfg = bench.config("event", subject);
    let ops = [Op::SubjectEvent { name: "remount".into() }];
    let err = run(&cfg, Plan::Replay(&ops)).expect_err("the event fails").to_string();
    assert!(err.contains("event remount") && err.contains("cannot remount"), "{err}");
    assert_work_directory_empty(&cfg.workdir);

    // An event the provider never declared, as a hand-written replay may
    // name one.
    let cfg = bench.config("undeclared", SubjectSpec::Plain);
    let err = run(&cfg, Plan::Replay(&ops)).expect_err("no such event").to_string();
    assert!(err.contains("not declared"), "{err}");
}

#[test]
fn a_failing_provider_is_an_error_not_a_divergence() {
    let bench = Bench::new();
    let subject = SubjectSpec::Command(CommandSpec {
        create: "echo no worktree for you >&2; exit 3".into(),
        remove: "true".into(),
        ..CommandSpec::default()
    });
    let cfg = bench.config("failing", subject);
    let err = run(&cfg, Plan::Generate { seed: 1, steps: 5, profile: Profile::All })
        .expect_err("a provider that cannot create must fail the run");
    let text = err.to_string();
    assert!(text.contains("create command failed"), "{text}");
    assert!(text.contains("no worktree for you"), "{text}");
    assert_work_directory_empty(&cfg.workdir);
}

/// Stock git, with its git directory somewhere else than `<worktree>/.git`:
/// the layout every mount-based subject has. Git then prints paths inside
/// the git directory absolute where a plain checkout prints them relative.
/// Both layouts must compare equal to the plain reference, in the states
/// where git names such paths and over generated git operations.
#[test]
fn stock_subjects_with_the_git_directory_elsewhere_pass() {
    let bench = Bench::new();
    let separate = SubjectSpec::Command(CommandSpec {
        create: "set -e\n\
                 git init -q --separate-git-dir \"$HR_ORACLE_SCRATCH/gitdir\" \"$HR_ORACLE_WORKTREE\"\n\
                 cd \"$HR_ORACLE_WORKTREE\"\n\
                 git fetch -q --update-head-ok \"$HR_ORACLE_SOURCE\" '+refs/heads/*:refs/heads/*' '+refs/tags/*:refs/tags/*'\n\
                 git checkout -q \"$HR_ORACLE_COMMIT\" --\n"
            .into(),
        remove: "rm -rf \"$HR_ORACLE_WORKTREE\" \"$HR_ORACLE_SCRATCH/gitdir\"".into(),
        ..CommandSpec::default()
    });
    // A linked worktree of a bare repository. `git worktree add` leaves
    // ORIG_HEAD behind, which the contract does not allow, so it is removed.
    let linked = SubjectSpec::Command(CommandSpec {
        create: "set -e\n\
                 git init -q --bare \"$HR_ORACLE_SCRATCH/repo.git\"\n\
                 cd \"$HR_ORACLE_SCRATCH/repo.git\"\n\
                 git fetch -q \"$HR_ORACLE_SOURCE\" '+refs/heads/*:refs/heads/*' '+refs/tags/*:refs/tags/*'\n\
                 git worktree add -q \"$HR_ORACLE_WORKTREE\" \"$HR_ORACLE_COMMIT\"\n\
                 cd \"$HR_ORACLE_WORKTREE\"\n\
                 git update-ref -d ORIG_HEAD\n"
            .into(),
        remove: "rm -rf \"$HR_ORACLE_WORKTREE\" \"$HR_ORACLE_SCRATCH/repo.git\"".into(),
        ..CommandSpec::default()
    });
    // A rebase that stops on a conflict, a status in that state, and a
    // second rebase, which git refuses with a message that names the rebase
    // state directory.
    let rebase = [
        Op::Git(GitOp::Rebase { upstream: "feature/conflict".into() }),
        Op::Git(GitOp::Status),
        Op::Git(GitOp::Rebase { upstream: "feature/clean".into() }),
        Op::Git(GitOp::RebaseAbort),
    ];
    for (name, subject) in [("separate", separate), ("linked", linked)] {
        let d = bench.verdict(&format!("{name}-rebase"), &subject, &rebase);
        assert_eq!(d.map(|d| (d.step, d.record, d.detail)), None, "{name}: rebase states");

        let cfg = bench.config(&format!("{name}-generated"), subject);
        let result =
            run(&cfg, Plan::Generate { seed: 1, steps: 120, profile: Profile::Git }).expect("run");
        expect_no_divergence(&result, &format!("{name}: generated git operations"));
        assert!(
            result.coverage.outcome("rebase:conflict") + result.coverage.outcome("merge:conflict")
                > 0
        );
    }
}

/// Stock git with a monitor that is right about tracked paths: every
/// tracked path whose stat data differs from the index is named, asked of
/// git itself. Results equal the plain reference, with one exception that
/// is stock git's own: with a monitor on, git does not re-read the stat
/// data of an entry the monitor has not named, so after `git mv` the moved
/// entry keeps its old ctime in the index and `git diff-files` lists it
/// until the next refresh. The oracle reports that, and passes the subject
/// when told to compare the unrefreshed index before the first operation
/// only.
#[test]
fn stock_git_with_a_correct_monitor_differs_only_in_unrefreshed_stat_data() {
    let bench = Bench::new();
    let subject = mutated(
        "printf '#!/bin/sh\\nprintf \"t\\\\0\"\\nexec git -c core.fsmonitor=false diff-files --name-only -z\\n' \\\n\
         > \"$HR_ORACLE_SCRATCH/monitor.sh\"\n\
         chmod +x \"$HR_ORACLE_SCRATCH/monitor.sh\"\n\
         git config core.fsmonitor \"$HR_ORACLE_SCRATCH/monitor.sh\"\n\
         git config core.fsmonitorHookVersion 2\n\
         git status >/dev/null",
    );
    let from = bench.tracked_plain_file();
    let moved = [
        Op::Git(GitOp::Mv { from: from.clone(), to: "zz-moved.txt".into() }),
        Op::Git(GitOp::Status),
        Op::Git(GitOp::Mv { from: "zz-moved.txt".into(), to: from }),
    ];
    let d = bench.verdict("strict", &subject, &moved).expect("the stale entry is reported");
    assert_eq!((d.step, d.record.as_str()), (1, "index-stat"), "{}", d.detail);
    assert!(d.detail.contains("only in subject") && d.detail.contains("zz-moved.txt"));
    assert!(d.also.is_empty(), "nothing else differs: {:?}", d.also);

    let mut cfg = bench.config("moved", subject.clone());
    cfg.index_stat = IndexStat::Initial;
    let result = run(&cfg, Plan::Replay(&moved)).expect("run");
    expect_no_divergence(&result, "git mv with a monitor");

    let mut cfg = bench.config("generated", subject);
    cfg.index_stat = IndexStat::Initial;
    let result =
        run(&cfg, Plan::Generate { seed: 2, steps: 120, profile: Profile::All }).expect("run");
    expect_no_divergence(&result, "stock git with a correct monitor");
    assert!(result.coverage.succeeded("git_mv") > 0, "no git mv in the run");
}

/// State a provider keeps inside the worktree, hidden from git through
/// `info/exclude` and named with an excluded root: the manifest skips it
/// and the status records drop its entries, in every form. Without the
/// excluded root the same subject is reported.
#[test]
fn excluded_roots_hide_provider_state_from_manifest_and_status() {
    let bench = Bench::new();
    let subject = mutated(
        "mkdir -p .provider/cache && echo state > .provider/state && echo x > .provider/cache/x\n\
         mkdir -p \"$(git rev-parse --git-dir)/info\"\n\
         echo '.provider/' >> \"$(git rev-parse --git-dir)/info/exclude\"",
    );
    let ops = [
        Op::Create { path: "docs/new.md".into(), content: Content::text(1, 30) },
        Op::Git(GitOp::Status),
        Op::Git(GitOp::AddAll),
        Op::Git(GitOp::Commit { message: "new".into() }),
        Op::Overwrite { path: "docs/new.md".into(), content: Content::text(2, 30) },
        Op::Git(GitOp::StashPush { include_untracked: true }),
        Op::Git(GitOp::StashPop),
    ];
    let seen = bench.verdict("visible", &subject, &ops).expect("provider state is visible");
    assert_eq!(seen.step, 0);
    assert!(seen.involves("status-ignored") && seen.involves("manifest"), "{:?}", seen.also);

    let mut cfg = bench.config("excluded", subject.clone());
    cfg.excluded_roots = vec![".provider".into()];
    let result = run(&cfg, Plan::Replay(&ops)).expect("run");
    expect_no_divergence(&result, "excluded root");

    // The root hides what is below it and nothing else.
    let mut cfg = bench.config("elsewhere", subject);
    cfg.excluded_roots = vec![".provider/cache".into()];
    let d = run(&cfg, Plan::Replay(&ops)).expect("run").divergence.expect("state outside the root");
    assert!(d.detail.contains(".provider/state"), "{}", d.detail);
    assert!(!d.detail.contains(".provider/cache/x"), "{}", d.detail);
}

/// The counters extension point: the subject's trace2 stream is captured per
/// step and reduced, per git command, to the counts the cost invariants
/// will be written against.
#[test]
fn trace2_counters_are_captured_per_step() {
    let bench = Bench::new();
    let mut cfg = bench.config("trace2", SubjectSpec::Plain);
    cfg.trace2 = true;
    let result =
        run(&cfg, Plan::Generate { seed: 2, steps: 12, profile: Profile::All }).expect("run");
    expect_no_divergence(&result, "trace2");
    // Step 0 is the initial observation, then one entry per step.
    assert_eq!(result.trace.len(), 13);
    for step in &result.trace {
        let observation = step.observation.as_ref().expect("every step was observed");
        assert_eq!(observation.malformed_lines, 0);
        // diff-files, four statuses, both diffs, ls-files, for-each-ref,
        // write-tree unless the index has conflicts.
        assert!(observation.processes() >= 9, "{observation:?}");
        assert_eq!(observation.of("status").count(), 4, "four status forms");
        assert_eq!(observation.of("diff-files").count(), 1);
        assert!(observation.refresh_passes() >= 1, "status must refresh the index");
        assert!(observation.directory_walks() >= 1, "status must look for untracked files");
        assert_eq!(observation.fsmonitor_queries(), 0, "fsmonitor is pinned off");
        // One command at most writes the index: the status that leads.
        assert!(
            observation.of("status").filter(|c| c.region("index/do_write_index") > 0).count() <= 1
        );
    }
    // A clean checkout of the fixture: no status needs more lstat calls
    // than a few per index entry.
    let first = result.trace[0].observation.as_ref().expect("initial observation");
    let entries = i64::try_from(bench.info.tracked_paths).expect("small");
    for status in first.of("status") {
        assert!(status.counter("index/refresh/sum_lstat") <= entries * 2, "{status:?}");
    }
}

/// The fsmonitor counter must count: with a hook configured, every command
/// that refreshes the index asks it.
#[test]
fn trace2_counts_fsmonitor_hook_queries() {
    let bench = Bench::new();
    let mut cfg = bench.config("fsm-trace", SubjectSpec::Faulty { fault: Fault::BlindFsmonitor });
    cfg.trace2 = true;
    // No operations: the initial observation alone runs status four times
    // with the hook configured.
    let result = run(&cfg, Plan::Replay(&[])).expect("run");
    assert_eq!(result.divergence, None, "blind, but nothing has changed yet");
    let observation = result.trace[0].observation.as_ref().expect("initial observation");
    assert!(observation.fsmonitor_queries() >= 4, "{observation:?}");
    assert_eq!(observation.fsmonitor_queries(), observation.region("fsm_hook/query"));
    for status in observation.of("status") {
        assert_eq!(status.region("fsm_hook/query"), 1, "{:?}", status.argv);
        assert!(status.child_processes >= 1, "the hook is a child process");
    }
    assert_eq!(observation.fsmonitor_applied(), 0, "the blind hook names no path");
}
