//! The checker, checked (R-TEST-CHECK-THE-CHECKER): each test breaks one
//! rule and shows a short sequence on which the model then differs from
//! the plain twin, and on which the unbroken rules do not.
//!
//! The last test is of another kind: a sequence on which the rules as
//! they are differ from the twin. It is a limit of the design, not of
//! this crate, and it is kept as a test so that it cannot be forgotten.

use hr_track::rules::RuleOptions;

use super::agent::Mutation;
use super::directed::base;
use super::git::{Cmd, Hook, Mode};
use super::sim::{Config, Sim, Step, git, p, status};
use super::world::FsOp;

const MS: u64 = 1_000_000;

/// The steps, a millisecond apart.
fn spaced(steps: Vec<Step>) -> Vec<Step> {
    steps.into_iter().flat_map(|step| [Step::Wait(MS), step]).collect()
}

/// The sequence passes with the rules as they are and fails with one
/// broken, in both untracked modes unless `modes` says otherwise.
fn caught(mutation: Mutation, modes: &[Mode], steps: Vec<Step>) -> Vec<String> {
    let steps = spaced(steps);
    let mut found = Vec::new();
    for mode in modes {
        for probe_every_query in [false, true] {
            let sound = base(*mode, 1, probe_every_query);
            if let Err((at, violation)) = Sim::run(&sound, &steps) {
                panic!("the unbroken rules fail at step {at}: {}", violation.0);
            }
        }
        let broken = Config {
            mutation: Some(mutation),
            options: RuleOptions::default(),
            ..base(*mode, 1, false)
        };
        match Sim::run(&broken, &steps) {
            Ok(_) => panic!("{mutation:?} is not caught in {mode:?} mode"),
            Err((_, violation)) => found.push(violation.0),
        }
    }
    found
}

const BOTH: &[Mode] = &[Mode::Normal, Mode::All];

fn fs(op: FsOp) -> Step {
    Step::Fs(op)
}

fn write(path: &str) -> Step {
    fs(FsOp::Write(p(path)))
}

fn delete(path: &str) -> Step {
    fs(FsOp::Delete(p(path)))
}

/// A status during which a tool changes the tree.
fn status_during(ops: Vec<FsOp>) -> Step {
    Step::Git {
        cmd: Cmd::Status { flag_all: false },
        hook: Hook::Asked,
        cache_off: false,
        persist: true,
        during: ops,
    }
}

#[test]
fn without_rule_1_an_edit_in_place_is_invisible() {
    let found = caught(
        Mutation::NoUpperPaths,
        BOTH,
        vec![
            write("a/b/t"),
            git(Cmd::AddUpdate),
            status(true),
            // Written in place: no directory changes, only the file.
            write("a/b/t"),
            status(true),
        ],
    );
    assert!(found[0].contains("twin:      [M a/b/t]"), "{}", found[0]);
}

#[test]
fn without_probe_paths_a_deleted_file_stays_listed() {
    // The file is made while git is scanning after a `/`, so no walk saw
    // it and only the probe of its directory can take it off the list.
    let found = caught(
        Mutation::NoProbes,
        BOTH,
        vec![
            write("s"),
            status_during(vec![FsOp::Write(p("a/b/u"))]),
            delete("a/b/u"),
            status(true),
        ],
    );
    assert!(found[0].contains("hyperrepo: [?? a/b/u, ?? s]"), "{}", found[0]);
}

#[test]
fn without_prefixes_a_replaced_directory_keeps_its_tracked_files() {
    let found = caught(
        Mutation::NoPrefixes,
        BOTH,
        vec![fs(FsOp::RemoveTree(p("a/b"))), fs(FsOp::Mkdir(p("a/b"))), status(true)],
    );
    assert!(found[0].contains("twin:      [D a/b/sub/s, D a/b/t]"), "{}", found[0]);
}

#[test]
fn a_repair_token_read_as_plain_leaves_the_cache_stale_after_everything() {
    // Finding 2 of the first git refutation: `/` consumed by a command
    // that does not scan. The file is made while git scans after a first
    // `/`, so no walk saw it; it is deleted, and a second `/` goes to
    // `git add -u`, which writes the repair token and reads no directory.
    let found = caught(
        Mutation::RepairIsPlain,
        BOTH,
        vec![
            write("s"),
            status_during(vec![FsOp::Write(p("a/b/u"))]),
            delete("a/b/u"),
            delete("s"),
            git(Cmd::AddUpdate),
            status(true),
        ],
    );
    assert!(found[0].contains("hyperrepo: [?? a/b/u]"), "{}", found[0]);
}

#[test]
fn a_worktree_found_by_the_token_answers_a_fork_from_its_source() {
    // Finding 2 of the reconciled refutation: an edit made only in the
    // fork is invisible, and a checkout would overwrite it.
    let found = caught(
        Mutation::TrustTokenId,
        BOTH,
        vec![
            write("a/b/t"),
            status(true),
            Step::Fork { reset_token: false },
            write("top"),
            status(true),
        ],
    );
    assert!(found[0].contains("twin:      [M a/b/t, M top]"), "{}", found[0]);
    let found = caught(
        Mutation::TrustTokenId,
        BOTH,
        vec![
            status(true),
            Step::Fork { reset_token: false },
            write("top"),
            git(Cmd::Checkout { write: vec![p("top")], delete: Vec::new(), force: false }),
        ],
    );
    assert!(found[0].contains("would overwrite a local change"), "{}", found[0]);
}

#[test]
fn an_epoch_that_survives_a_backward_clock_step_hides_a_deletion() {
    let found = caught(
        Mutation::EpochNeverEnds,
        BOTH,
        vec![
            // The directory's node is invalid on disk, so the next status
            // reads it, and a tool adds a file while it does: cached, and
            // never seen by a walk.
            git(Cmd::RmCached(p("a/b/t"))),
            status_during(vec![FsOp::Write(p("a/b/u"))]),
            Step::ClockJump(-1_000_000_000),
            delete("a/b/u"),
            Step::Wait(2_000_000_000),
            status(true),
        ],
    );
    assert!(found[0].contains("?? a/b/u"), "{}", found[0]);
}

#[test]
fn a_verdict_that_outlives_its_ignore_rule_hides_files_below_the_root() {
    // Finding 4 of the first git refutation.
    let found = caught(
        Mutation::VerdictsNeverExpire,
        BOTH,
        vec![
            fs(FsOp::Mkdir(p("a/nm"))),
            write("a/nm/a"),
            status(true),
            fs(FsOp::SetIgnore(p("nm"), false)),
            status(true),
            git(Cmd::Add(p("a/nm/a"))),
            fs(FsOp::Mkdir(p("a/nm/sub"))),
            write("a/nm/sub/d"),
            status(true),
            delete("a/nm/sub/d"),
            write("a/nm/sub/e"),
            status(true),
            delete("a/nm/sub/e"),
            status(true),
        ],
    );
    assert!(found[0].contains("a/nm/sub/"), "{}", found[0]);
}

#[test]
fn without_the_seen_set_a_deletion_during_an_undone_clock_step_is_invisible() {
    // The clock steps back and forward again between two answers: the
    // offset the next answer reads is the stored one, so the epoch goes
    // on, and what changed in between carries change times older than
    // the stamp. Rules 2 and 5 see nothing. Rule 4 reads state, not
    // time: the file was seen and is gone. (The random runs found this
    // one, after 100,000 sequences.)
    let found = caught(
        Mutation::NoSeenSet,
        BOTH,
        vec![
            write("a/b/n"),
            git(Cmd::Add(p("a/b/n"))),
            status(true),
            Step::ClockJump(-1_000_000_000),
            delete("a/b/n"),
            Step::ClockJump(1_000_000_000),
            status(true),
        ],
    );
    assert!(found[0].contains("twin:      [D a/b/n]"), "{}", found[0]);
}

/// A limit of the design that this crate cannot close: a backward step
/// of the clock that is undone before the next answer.
///
/// `EpochBinding::check` compares the clock offset at an answer with the
/// stored one, so it sees a step only if the step is still there when
/// the next answer is made. Between two answers the clock can step back
/// and forward again (two time sources that disagree, a correction that
/// is corrected). Changes made in between carry change times older than
/// stamps already issued, and the epoch does not end. Rule 4 covers
/// every path a walk has seen. What is left is a path no walk saw:
/// made after a walk, cached or made valid by the git process that
/// asked, and deleted during the excursion.
///
/// Closing it needs the agent to learn of every step when it happens
/// (the kernel reports one through a timer armed with
/// `TFD_TIMER_CANCEL_ON_SET`) and to end the epoch then. Until it does,
/// this test pins the limit: when the rules stop differing here, it
/// fails, and it and this paragraph go.
#[test]
fn a_backward_clock_step_undone_before_the_next_answer_is_a_limit_of_the_design() {
    let steps = spaced(vec![
        // The directory's node is invalid on disk, so the next status
        // reads it, and a tool adds a file while it does: cached, and
        // never seen by a walk.
        git(Cmd::RmCached(p("a/b/t"))),
        status_during(vec![FsOp::Write(p("a/b/u"))]),
        Step::ClockJump(-1_000_000_000),
        delete("a/b/u"),
        Step::ClockJump(1_000_000_000),
        status(true),
    ]);
    for mode in BOTH {
        let outcome = Sim::run(&base(*mode, 1, false), &steps);
        let Err((at, violation)) = outcome else {
            panic!("the undone clock step is no longer a limit: remove this test")
        };
        assert_eq!(at, steps.len() - 1);
        assert!(violation.0.contains("hyperrepo: [?? a/b/t, ?? a/b/u]"), "{}", violation.0);
        // With rule 2 on every query the directory is probed whatever
        // its change time says: the S2 fallback closes this for
        // untracked files.
        assert!(Sim::run(&base(*mode, 1, true), &steps).is_ok());
    }
}

/// The model's own check: an upper that does not merge to the twin is
/// reported, whatever git says.
#[test]
fn a_wrong_upper_is_caught_by_the_world_itself() {
    let mut sim = Sim::new(&base(Mode::Normal, 1, false));
    sim.step(&write("a/b/u")).unwrap();
    sim.world.upper.entries.remove(&p("a/b/u"));
    let error = sim.world.check().unwrap_err();
    assert!(error.contains("does not merge"), "{error}");
}
