//! Determinism: the oracle's verdict and the reference twin's observations
//! are a function of the operation list, not of the wall clock, the cadence
//! of observations or how fast the machine is. And a run leaves nothing
//! behind.
//!
//! Stock git records timestamps in whole seconds and decides from them
//! whether an index entry is up to date. Commands act on that without
//! reading content: `git diff-files` lists a stale entry, `reset --hard`
//! replaces its inode (which a handle opened earlier, or a hard link, makes
//! visible), `reset --merge` refuses. So anything that makes an entry stale
//! or not depending on the second it happened in makes two runs of one
//! replay, or two stock checkouts made a second apart, differ. These tests
//! pin the cases found in review.

// Test helpers outside `#[test]` functions unwrap and panic like tests do.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;

use common::{Bench, Live, PLAIN, REMOVE, assert_work_directory_empty, sleep_until_phase};
use hr_oracle::faulty::Fault;
use hr_oracle::generator::Profile;
use hr_oracle::ops::{Content, GitOp, Op, ResetMode};
use hr_oracle::provider::{CommandSpec, SubjectSpec};
use hr_oracle::runner::{Plan, run};
use hr_oracle::trace2::Trace2Summary;

/// Five operations, all of which the generator can produce in this order.
/// The chmod pair leaves `path` exactly as it was, except for its ctime.
/// Whether `reset --hard` then replaces the file decides where the write
/// through the old handle lands, and so what status says at the end.
fn handle_then_chmod_pair_then_reset(path: &str) -> Vec<Op> {
    vec![
        Op::HandleOpen { slot: 0, path: path.to_owned() },
        Op::Chmod { path: path.to_owned(), exec: true },
        Op::Chmod { path: path.to_owned(), exec: false },
        Op::Git(GitOp::Reset { mode: ResetMode::Hard, rev: "HEAD".into() }),
        Op::HandleWrite { slot: 0, offset: 0, seed: 99, len: 16 },
    ]
}

/// The same replay, started at different points of the wall-clock second,
/// with no observation between the operations: nothing refreshes the index
/// on the way. The reference twin must show the same at the end every time.
#[test]
fn sparse_replay_does_not_depend_on_the_wall_clock_phase() {
    let bench = Bench::new();
    let path = bench.tracked_plain_file();
    let ops = handle_then_chmod_pair_then_reset(&path);

    let mut by_digest: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for (round, phase) in [20, 150, 300, 450, 600, 750, 900, 970].into_iter().enumerate() {
        let mut cfg = bench.config(&format!("phase-{round}"), SubjectSpec::Plain);
        cfg.observe_every = 100;
        sleep_until_phase(phase);
        let result = run(&cfg, Plan::Replay(&ops)).expect("run");
        assert_work_directory_empty(&cfg.workdir);
        assert_eq!(result.divergence, None, "plain against plain");
        by_digest.entry(result.digests.last().expect("digests").clone()).or_default().push(phase);
    }
    assert_eq!(
        by_digest.len(),
        1,
        "the same replay gave {} different final reference observations; \
         start phases (ms into the second) per digest: {by_digest:#?}",
        by_digest.len()
    );
}

/// The same with an observation after every step.
#[test]
fn dense_replay_does_not_depend_on_the_wall_clock_phase() {
    let bench = Bench::new();
    let path = bench.tracked_plain_file();
    let ops = handle_then_chmod_pair_then_reset(&path);
    let mut digests: BTreeMap<Vec<String>, Vec<u64>> = BTreeMap::new();
    for (round, phase) in [20, 300, 600, 900, 150, 750].into_iter().enumerate() {
        let cfg = bench.config(&format!("dense-{round}"), SubjectSpec::Plain);
        sleep_until_phase(phase);
        let result = run(&cfg, Plan::Replay(&ops)).expect("run");
        assert_eq!(result.divergence, None);
        digests.entry(result.digests).or_default().push(phase);
    }
    assert_eq!(digests.len(), 1, "phases per digest list: {:?}", digests.values());
}

/// The plain recipe as a command provider, except that the checkout happens
/// just after the next second boundary that is at least a second away. Stock
/// git throughout; the only difference to the reference is WHEN the files
/// were written. Any real provider differs from the reference in that way.
fn slow_but_plain_provider() -> SubjectSpec {
    let create = r#"
set -e
git init -q "$HR_ORACLE_WORKTREE"
cd "$HR_ORACLE_WORKTREE"
git fetch -q --update-head-ok "$HR_ORACLE_SOURCE" '+refs/heads/*:refs/heads/*' '+refs/tags/*:refs/tags/*'
sleep 1
start=$(date +%s)
while [ "$(date +%s)" = "$start" ]; do sleep 0.01; done
git checkout -q "$HR_ORACLE_COMMIT" --
"#;
    SubjectSpec::Command(CommandSpec {
        create: create.into(),
        remove: REMOVE.into(),
        ..CommandSpec::default()
    })
}

/// A subject that is a plain stock checkout, made a second later than the
/// reference, must pass: at a sparse cadence, where nothing refreshes the
/// index between the operations, and at the default one, where the
/// unrefreshed index is itself observed.
#[test]
fn a_plain_checkout_made_a_second_later_passes() {
    let bench = Bench::new();
    let path = bench.tracked_plain_file();
    let ops = handle_then_chmod_pair_then_reset(&path);
    // A hard link, then the other name removed, by the oracle and by git.
    let mut links = vec![
        Op::HardLink { src: path.clone(), dst: "zz-link.txt".into() },
        Op::Delete { path: "zz-link.txt".into() },
        Op::HardLink { src: path.clone(), dst: "zz-link2.txt".into() },
        Op::Git(GitOp::AddAll),
        Op::Git(GitOp::Rm { path: path.clone(), cached: false, force: true, recursive: false }),
        Op::Git(GitOp::Status),
    ];
    links.extend([
        Op::RenameFile { from: "zz-link2.txt".into(), to: "zz-away.txt".into() },
        Op::RenameFile { from: "zz-away.txt".into(), to: "zz-link2.txt".into() },
        Op::Git(GitOp::Reset { mode: ResetMode::Hard, rev: "HEAD".into() }),
    ]);

    let mut divergences = Vec::new();
    for attempt in 0..4 {
        for (name, ops, every) in
            [("pair", &ops, 100), ("links", &links, 100), ("dense", &links, 1)]
        {
            let mut cfg =
                bench.config(&format!("slow-{name}-{attempt}"), slow_but_plain_provider());
            cfg.observe_every = every;
            let result = run(&cfg, Plan::Replay(ops)).expect("run");
            assert_work_directory_empty(&cfg.workdir);
            if let Some(d) = result.divergence {
                divergences.push(format!(
                    "{name}, attempt {attempt}: step {} record {}\n{}",
                    d.step, d.record, d.detail
                ));
            }
        }
    }
    assert!(
        divergences.is_empty(),
        "{} of 12 runs reported a divergence between two stock checkouts:\n{}",
        divergences.len(),
        divergences.join("\n")
    );
}

/// `git mv` renames the file, which changes the ctime of its inode. A git
/// without monitor records the new stat data; a git with a monitor keeps
/// the old. So that the two always differ in whole seconds, and never by
/// the clock, the rename must land in a later second than the file's
/// newest timestamp, however fast the machine is.
#[test]
fn git_mv_leaves_the_second_of_the_file_it_moves() {
    use std::os::unix::fs::MetadataExt;
    let bench = Bench::new();
    let path = bench.tracked_plain_file();
    let mut live = Live::new(&bench, "live", &SubjectSpec::Plain);
    let stamp = |live: &Live, name: &str| {
        let meta = std::fs::symlink_metadata(live.subject.worktree.join(name)).expect("lstat");
        meta.ctime().max(meta.mtime())
    };
    // Straight after the checkout, and straight after another move, with
    // nothing in between that would let a second pass on its own.
    let mut from = path;
    for (step, to) in ["zz-moved-1.txt", "zz-moved-2.txt", "zz-moved-3.txt"].into_iter().enumerate()
    {
        let before = stamp(&live, &from);
        let op = Op::Git(GitOp::Mv { from: from.clone(), to: to.into() });
        let outcome = live.subject.apply(&live.env, step as u64 + 1, &op).expect("git mv");
        assert_eq!(outcome.code, 0, "{}", String::from_utf8_lossy(&outcome.stderr));
        assert!(stamp(&live, to) > before, "git mv {from} {to} stayed within the second");
        // The reference gets the same, so that the pair can be compared.
        live.reference.apply(&live.env, step as u64 + 1, &op).expect("git mv");
        from = to.to_owned();
    }
    assert_eq!(live.compare(), None, "plain against plain");
}

/// A subject told to trust only size and mtime (`core.checkStat=minimal`,
/// `core.trustctime=false`) misses a same-size rewrite that restores mtime,
/// unless the index entry happens to be in git's racy window, where git
/// compares content after all. Whether it is depends on whether the index
/// was last written in the second of the file's mtime. The oracle must
/// report the defect whatever that second was.
///
/// The two lists do the same to one tracked file. List B only adds a touch
/// of an unrelated untracked file before the `git status` that refreshes the
/// index, which moves that status into the next second.
#[test]
fn minimal_stat_verdict_does_not_depend_on_the_second_of_the_last_index_write() {
    let bench = Bench::new();
    let path = bench.tracked_plain_file();
    let subject = SubjectSpec::Faulty { fault: Fault::MinimalStat };

    let make_pin = Op::Create { path: "zz-pin.txt".into(), content: Content::text(1, 10) };
    let touch_pin = Op::Touch { path: "zz-pin.txt".into() };
    let touch = Op::Touch { path: path.clone() };
    let status = Op::Git(GitOp::Status);
    let rewrite = Op::RewriteSameSize { path, seed: 5, restore_mtime: true };

    let list_a =
        vec![make_pin.clone(), touch_pin.clone(), touch.clone(), status.clone(), rewrite.clone()];
    let list_b = vec![make_pin, touch_pin.clone(), touch, touch_pin, status, rewrite];

    let mut verdicts = Vec::new();
    for round in 0..3 {
        for (name, ops) in [("A", &list_a), ("B", &list_b)] {
            for every in [100, 1] {
                let mut cfg =
                    bench.config(&format!("minimal-{name}-{round}-{every}"), subject.clone());
                cfg.observe_every = every;
                let result = run(&cfg, Plan::Replay(ops)).expect("run");
                assert_work_directory_empty(&cfg.workdir);
                let seen = result.divergence.as_ref().map(|d| (d.step, d.involves("status")));
                verdicts.push((round, name, every, seen));
            }
        }
    }
    // Caught every time, at the rewrite, and visible in what status says.
    let wrong: Vec<_> = verdicts
        .iter()
        .filter(|(_, name, _, seen)| {
            let last = if *name == "A" { 5 } else { 6 };
            *seen != Some((last, true))
        })
        .collect();
    assert!(wrong.is_empty(), "not caught at the rewrite in: {wrong:#?}\nall: {verdicts:#?}");
}

/// What trace2 counts and what it does not promise. The counters of one
/// replay, started at different points of the second: the compared
/// observations are equal and so is the number of git processes. Index
/// writes and content reads are not asserted to be equal: stock git verifies
/// an entry by content, and rewrites the index, for as long as the entry is
/// not older than the index file, so those counts follow the clock. They
/// have to stay within what the operations can explain.
#[test]
fn trace2_process_counts_are_stable_and_the_rest_is_bounded() {
    let bench = Bench::new();
    let path = bench.tracked_plain_file();
    let ops = vec![
        Op::Chmod { path: path.clone(), exec: true },
        Op::Chmod { path, exec: false },
        Op::Git(GitOp::Status),
    ];

    let mut digests = Vec::new();
    let mut processes = Vec::new();
    for (round, phase) in [20, 250, 500, 750, 900, 960].into_iter().enumerate() {
        let mut cfg = bench.config(&format!("trace-{round}"), SubjectSpec::Plain);
        cfg.trace2 = true;
        sleep_until_phase(phase);
        let result = run(&cfg, Plan::Replay(&ops)).expect("run");
        assert_work_directory_empty(&cfg.workdir);
        assert_eq!(result.divergence, None, "plain against plain");
        digests.push(result.digests.clone());

        let mut total = Trace2Summary::default();
        for step in &result.trace {
            total.absorb(&step.operation);
            if let Some(observation) = &step.observation {
                total.absorb(observation);
            }
        }
        assert_eq!(total.malformed_lines, 0);
        processes.push(total.processes());
        // Upper bounds: at most one index write per git process, and a
        // content read needs an entry that is stale or racy, of which a
        // process can find at most every tracked path.
        assert!(total.index_writes() <= total.processes(), "{total:?}");
        let tracked = i64::try_from(bench.info.tracked_paths).unwrap();
        let processes = i64::try_from(total.processes()).unwrap();
        assert!(total.refresh_content_scans() <= tracked * processes);
        // The chmod pair leaves the entry stale whatever the clock says, so
        // at least one command had to read the file to find it unchanged.
        assert!(total.refresh_content_scans() >= 1, "{total:?}");
    }
    assert!(digests.windows(2).all(|w| w[0] == w[1]), "reference observations differ between runs");
    assert!(processes.windows(2).all(|w| w[0] == w[1]), "git process counts differ: {processes:?}");
}

/// A run that fails while creating the twins leaves nothing in the work
/// directory, the pinned git environment included.
#[test]
fn a_failed_twin_creation_leaves_the_work_directory_empty() {
    let bench = Bench::new();
    let subject = SubjectSpec::Command(CommandSpec {
        create: "exit 3".into(),
        remove: "true".into(),
        ..CommandSpec::default()
    });
    let cfg = bench.config("failing", subject);
    run(&cfg, Plan::Generate { seed: 1, steps: 3, profile: Profile::All })
        .expect_err("the provider cannot create a worktree");
    assert_work_directory_empty(&cfg.workdir);

    // A revision the source does not have: the reference twin fails.
    let mut cfg = bench.config("no-such-rev", SubjectSpec::Plain);
    cfg.commit = "no-such-rev".into();
    run(&cfg, Plan::Replay(&[])).expect_err("the revision does not exist");
    assert_work_directory_empty(&cfg.workdir);
}

#[test]
fn a_passing_run_leaves_the_work_directory_empty() {
    let bench = Bench::new();
    let cfg = bench.config("passing", SubjectSpec::Plain);
    let result =
        run(&cfg, Plan::Generate { seed: 1, steps: 5, profile: Profile::All }).expect("run");
    assert_eq!(result.divergence, None);
    assert_work_directory_empty(&cfg.workdir);
}

/// When the provider's own teardown fails, something of it may still be
/// attached to the worktree. The oracle must not delete through it.
#[test]
fn a_failed_provider_teardown_is_an_error_and_nothing_is_deleted_behind_it() {
    let bench = Bench::new();
    let subject = SubjectSpec::Command(CommandSpec {
        create: format!("set -e\n{PLAIN}"),
        remove: "echo still mounted >&2; exit 4".into(),
        ..CommandSpec::default()
    });
    let cfg = bench.config("stuck", subject);
    let err = run(&cfg, Plan::Replay(&[])).expect_err("the teardown failed").to_string();
    assert!(err.contains("still mounted") && err.contains("was left in place"), "{err}");
    assert!(cfg.workdir.join("subject/wt/.git").is_dir(), "the subject worktree was deleted");
    assert!(!cfg.workdir.join("reference").exists(), "the reference twin stays removable");
    assert!(!cfg.workdir.join("env").exists());
}

/// A replay file is data from outside. Its paths cannot reach out of the
/// twins, by their spelling or through a symlink it makes itself, and the
/// refusal is the same in both twins, so it is not a divergence either.
#[test]
fn replayed_paths_cannot_leave_the_worktree() {
    let bench = Bench::new();
    let content = || Content::text(1, 8);
    let ops = vec![
        Op::Symlink { path: "up".into(), target: "..".into() },
        Op::Create { path: "up/escaped.txt".into(), content: content() },
        Op::Symlink { path: "docs/up".into(), target: "../..".into() },
        Op::Create { path: "../escaped.txt".into(), content: content() },
        Op::Create { path: ".GIT/escaped.txt".into(), content: content() },
        Op::Symlink { path: "into-git".into(), target: ".git".into() },
        Op::Create { path: "into-git/escaped.txt".into(), content: content() },
        Op::Symlink { path: "abs".into(), target: "/tmp".into() },
        // The fixture commits `apps-link -> apps`: inside, so it works.
        Op::Create { path: "apps-link/through-a-link.txt".into(), content: content() },
    ];
    let cfg = bench.config("fence", SubjectSpec::Plain);
    let result = run(&cfg, Plan::Replay(&ops)).expect("run");
    assert_eq!(result.divergence, None);
    let failed = result.coverage.kinds.values().map(|s| s.failed).sum::<u64>();
    assert_eq!(failed, 6, "{:#?}", result.coverage);
    // Everything the run made is gone with the twins, and nothing was made
    // next to them.
    assert_work_directory_empty(&cfg.workdir);
    assert!(!bench.path("escaped.txt").exists());
}
