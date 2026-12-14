//! Review the reviewer: every deliberately broken subject must be caught.
//!
//! Each fault injects one class of defect. The oracle must report a
//! divergence within a bounded number of steps, write a replay file that
//! reproduces it, and shrink it to a short sequence that still fails.

// Test helpers outside `#[test]` functions unwrap and panic like tests do.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{Bench, assert_work_directory_empty};
use hr_oracle::faulty::Fault;
use hr_oracle::generator::Profile;
use hr_oracle::ops::{Content, GitOp, Op};
use hr_oracle::provider::SubjectSpec;
use hr_oracle::replay::ReplayFile;
use hr_oracle::report::{Session, Summary, run_session};
use hr_oracle::runner::{ContentPolicy, IndexStat, Plan, run};

/// Upper bound on the steps a fault may survive. Generous on purpose: the
/// claim under test is "always caught", not "caught fast".
const STEP_BOUND: u64 = 400;
const SHRINK_BUDGET: usize = 80;

struct Caught {
    bench: Bench,
    summary: Summary,
    replay: ReplayFile,
    shrunk: ReplayFile,
}

/// Run the oracle against `fault` and check everything every fault must
/// satisfy. Fault-specific expectations are left to the caller.
fn catch(fault: Fault, seed: u64, profile: Profile) -> Caught {
    let bench = Bench::new();
    let subject = SubjectSpec::Faulty { fault };
    let cfg = bench.config("run", subject.clone());
    let session = Session {
        cfg: cfg.clone(),
        report_dir: bench.path("reports"),
        name: fault.name().to_owned(),
        shrink_runs: SHRINK_BUDGET,
        record: None,
    };
    let plan = Plan::Generate { seed, steps: STEP_BOUND, profile };
    let summary = run_session(&session, plan, &mut |_| {}).expect("session");
    assert_work_directory_empty(&cfg.workdir);

    // 1. A divergence report.
    let divergence = summary
        .divergence
        .clone()
        .unwrap_or_else(|| panic!("fault {} survived {STEP_BOUND} steps undetected", fault.name()));
    assert_eq!(summary.status, "divergence");
    assert!(divergence.step <= STEP_BOUND);
    assert!(!divergence.record.is_empty());
    assert!(!divergence.detail.is_empty(), "a divergence must say what differs");
    let text = summary.render();
    assert!(text.starts_with(&format!("DIVERGENCE seed={seed} ")), "{text}");
    assert!(text.contains(&divergence.record), "{text}");

    // 2. A replay file that reproduces exactly that divergence.
    let replay_path = summary.replay_file.clone().expect("replay file path");
    let replay = ReplayFile::load(&replay_path).expect("replay file");
    assert_eq!(replay.subject, subject);
    assert_eq!(replay.seed, Some(seed));
    assert_eq!(replay.ops.len() as u64, divergence.step);
    assert_eq!(replay.divergence.as_ref(), Some(&divergence));
    let replayed =
        run(&bench.config("replay", subject.clone()), Plan::Replay(&replay.ops)).expect("replay");
    let again = replayed.divergence.expect("the replay file must reproduce the divergence");
    assert_eq!(again.step, divergence.step);
    assert_eq!(again.record, divergence.record);
    assert_eq!(again.detail, divergence.detail);

    // 3. A shrunk sequence that is no longer and still fails.
    let shrunk_summary = summary.shrunk.clone().expect("shrunk summary");
    let shrunk_path = summary.shrunk_file.clone().expect("shrunk file path");
    let shrunk = ReplayFile::load(&shrunk_path).expect("shrunk file");
    assert_eq!(shrunk.ops, shrunk_summary.ops);
    assert_eq!(shrunk.shrunk_from, Some(replay.ops.len()));
    assert!(shrunk.ops.len() <= replay.ops.len());
    assert!(shrunk_summary.runs <= SHRINK_BUDGET);
    let rerun =
        run(&bench.config("shrunk", subject), Plan::Replay(&shrunk.ops)).expect("shrunk run");
    let still = rerun.divergence.expect("the shrunk sequence must still diverge");
    assert_eq!(Some(&still), shrunk.divergence.as_ref());
    assert_eq!(still.step, shrunk.ops.len() as u64, "a shrunk sequence ends at its divergence");

    // The same operations on a healthy subject must pass: the divergence is
    // the fault's doing, not the sequence's.
    let healthy = run(&bench.config("healthy", SubjectSpec::Plain), Plan::Replay(&shrunk.ops))
        .expect("healthy run");
    assert_eq!(healthy.divergence, None, "the shrunk sequence diverges without the fault");

    Caught { bench, summary, replay, shrunk }
}

/// The file the wrong-content fault breaks: the first tracked regular file
/// that is not a dotfile and has at least eight bytes.
fn first_tracked_regular_file(bench: &Bench) -> String {
    let env_dir = bench.path("probe-env");
    let env = hr_oracle::gitenv::GitEnv::prepare(&env_dir, &bench.path("")).expect("git env");
    let out = env.git_ok(&bench.source(), 0, &["ls-files"]).expect("ls-files");
    let _ = std::fs::remove_dir_all(env_dir);
    out.stdout_text()
        .lines()
        .find(|p| {
            !p.rsplit('/').next().unwrap_or(p).starts_with('.')
                && std::fs::symlink_metadata(bench.source().join(p))
                    .is_ok_and(|m| m.file_type().is_file() && m.len() >= 8)
        })
        .expect("a tracked regular file")
        .to_owned()
}

#[test]
fn dropped_write_is_caught() {
    let caught = catch(Fault::DropWrite, 101, Profile::Files);
    // The lost write, plus at most the operation that made its target.
    assert!(caught.shrunk.ops.len() <= 2, "{:?}", caught.shrunk.ops);
    assert!(matches!(
        caught.shrunk.ops.last(),
        Some(Op::Create { .. } | Op::Overwrite { .. } | Op::Append { .. } | Op::WriteText { .. })
    ));
}

#[test]
fn lost_executable_bit_is_caught() {
    let caught = catch(Fault::LoseExec, 102, Profile::Files);
    // The chmod, plus at most the operation that made its target.
    assert!(caught.shrunk.ops.len() <= 2, "{:?}", caught.shrunk.ops);
    assert!(matches!(caught.shrunk.ops.last(), Some(Op::Chmod { exec: true, .. })));
    let detail = &caught.summary.shrunk.as_ref().expect("shrunk").divergence.detail;
    assert!(detail.contains("only in reference"), "{detail}");
}

#[test]
fn stale_content_after_overwrite_is_caught() {
    let caught = catch(Fault::StaleContent, 103, Profile::Files);
    // The overwrite, plus at most the operation that made its target.
    assert!(caught.shrunk.ops.len() <= 2, "{:?}", caught.shrunk.ops);
    assert!(matches!(caught.shrunk.ops.last(), Some(Op::Overwrite { .. })));
}

#[test]
fn blind_fsmonitor_is_caught_through_git_status() {
    let caught = catch(Fault::BlindFsmonitor, 104, Profile::Files);
    // Content is the same in both twins here. What differs is what git
    // says about it: every status form must trip, and the unrefreshed index
    // before them.
    let divergence = caught.summary.divergence.as_ref().expect("divergence");
    assert_eq!(divergence.record, "index-stat", "{}", divergence.detail);
    assert!(divergence.detail.contains("only in reference"), "{}", divergence.detail);
    for form in ["status-default", "status-config-all", "status", "status-ignored"] {
        assert!(divergence.involves(form), "{form} agreed: {:?}", divergence.also);
    }
    assert!(!divergence.involves("manifest"), "the working trees are equal");
    // A change to a tracked file, plus at most the operation that set it up.
    assert!(caught.shrunk.ops.len() <= 2, "{:?}", caught.shrunk.ops);
}

#[test]
fn stale_untracked_cache_is_caught_through_default_mode_status() {
    let caught = catch(Fault::StaleUntrackedCache, 107, Profile::Files);
    let divergence = caught.summary.divergence.as_ref().expect("divergence");
    // The hook is honest about tracked paths, so only a form of status that
    // consults the untracked cache can be wrong: the default mode, or the
    // configured "all" mode when the cache was last written in that mode.
    assert!(
        ["status-default", "status-config-all"].contains(&divergence.record.as_str()),
        "{}: {}",
        divergence.record,
        divergence.detail
    );
    assert!(divergence.detail.contains("only in reference"), "{}", divergence.detail);
    assert!(divergence.detail.contains("\n    ? "), "{}", divergence.detail);
    for form in ["index-stat", "status-ignored", "diff", "ls-files-stage", "manifest"] {
        assert!(!divergence.involves(form), "{form} differs: {:?}", divergence.also);
    }
    // One new untracked file, plus at most what made its directory.
    assert!(caught.shrunk.ops.len() <= 2, "{:?}", caught.shrunk.ops);
}

/// The same fault with git commands in the mix. Commands other than status
/// consume the hook's answers and rewrite the index in between; the cache
/// must still be found stale.
#[test]
fn stale_untracked_cache_is_caught_in_the_mixed_profile() {
    let bench = Bench::new();
    let mut cfg = bench.config("mixed", SubjectSpec::Faulty { fault: Fault::StaleUntrackedCache });
    // Any monitor, this one included, makes stock git skip the stat refresh
    // of entries it has not named, which `git mv` then shows in the
    // unrefreshed index. That is not the fault under test, so the index is
    // only looked at before the first operation, as for a real monitor.
    cfg.index_stat = IndexStat::Initial;
    let result = run(&cfg, Plan::Generate { seed: 207, steps: STEP_BOUND, profile: Profile::All })
        .expect("run");
    let divergence = result.divergence.expect("survived the mixed profile");
    // Seen by a status form that consults the cache, or by a generated
    // `git status`, which is the default form.
    assert!(
        divergence.involves("status-default")
            || divergence.involves("status-config-all")
            || matches!(divergence.op, Some(Op::Git(GitOp::Status))),
        "{} {:?}: {}",
        divergence.record,
        divergence.also,
        divergence.detail
    );
    assert!(!divergence.involves("manifest"), "the working trees are equal");
}

#[test]
fn skipped_checkout_path_is_caught_before_any_operation() {
    let caught = catch(Fault::SkippedPath, 105, Profile::All);
    let divergence = caught.summary.divergence.as_ref().expect("divergence");
    // skip-worktree keeps git status clean. The flag shows in the index
    // listing and the missing file in the manifest.
    assert_eq!(divergence.step, 0);
    assert_eq!(divergence.op, None);
    assert_eq!(divergence.record, "ls-files-stage", "{}", divergence.detail);
    assert!(divergence.involves("manifest"), "{:?}", divergence.also);
    assert!(!divergence.involves("status") && !divergence.involves("status-default"));
    assert!(caught.replay.ops.is_empty());
    assert!(caught.shrunk.ops.is_empty());
    assert!(caught.bench.info.tracked_paths > 0);
}

#[test]
fn restored_mtime_under_minimal_stat_is_caught() {
    let caught = catch(Fault::MinimalStat, 106, Profile::Files);
    let divergence = caught.summary.divergence.as_ref().expect("divergence");
    // The reference notices a change through ctime; the subject, told to
    // trust size and mtime only, does not. With file operations only, every
    // difference between the twins is one that ctime alone gives away.
    assert_eq!(divergence.record, "index-stat", "{}", divergence.detail);
    assert!(divergence.detail.contains("only in reference"), "{}", divergence.detail);
    assert_eq!(caught.shrunk.ops.len(), 1, "{:?}", caught.shrunk.ops);
}

/// The rewrite that restores mtime, on a file the run touched before, and
/// on one it never touched: status itself is wrong in the subject.
#[test]
fn restored_mtime_under_minimal_stat_shows_in_status() {
    let bench = Bench::new();
    let path = bench.tracked_plain_file();
    let subject = SubjectSpec::Faulty { fault: Fault::MinimalStat };
    let rewrite = Op::RewriteSameSize { path: path.clone(), seed: 9, restore_mtime: true };
    let fresh = vec![rewrite.clone()];
    let touched_first = vec![
        Op::Append { path: path.clone(), content: Content::text(2, 20) },
        Op::Git(GitOp::CommitAll { message: "touched".into() }),
        rewrite,
    ];
    for (name, ops) in [("fresh", fresh), ("touched", touched_first)] {
        let d = bench.verdict(name, &subject, &ops).unwrap_or_else(|| panic!("{name}: passed"));
        assert_eq!(d.step, ops.len() as u64, "{name}: {}", d.detail);
        for form in ["status-default", "status", "diff"] {
            assert!(d.involves(form), "{name}: {form} agreed: {} {:?}", d.record, d.also);
        }
    }
}

/// A file with the wrong bytes and stat data git accepts: only reading the
/// content can tell. Every observation reads everything by default, so the
/// fault is found before any operation.
#[test]
fn wrong_content_is_caught_by_the_content_hash() {
    let caught = catch(Fault::WrongContent, 108, Profile::All);
    let divergence = caught.summary.divergence.as_ref().expect("divergence");
    assert_eq!(divergence.step, 0);
    assert_eq!(divergence.record, "manifest", "{}", divergence.detail);
    assert!(divergence.also.is_empty(), "git noticed after all: {:?}", divergence.also);
    assert!(caught.shrunk.ops.is_empty());
}

/// The cold policy reads a file only once an operation named it, so that
/// operations meet files nobody has read. The wrong file is then not found
/// at the start. It must still be found: at the last observation, which
/// reads everything, or earlier when an operation touches it.
#[test]
fn wrong_content_is_still_caught_when_files_are_read_lazily() {
    let bench = Bench::new();
    let subject = SubjectSpec::Faulty { fault: Fault::WrongContent };
    // Operations on new paths only: the victim stays unread until the end.
    let ops: Vec<Op> = (0..4)
        .map(|n| Op::Create { path: format!("cold/new{n}.txt"), content: Content::text(n, 30) })
        .collect();
    let mut cfg = bench.config("cold", subject.clone());
    cfg.content = ContentPolicy::Cold;
    let result = run(&cfg, Plan::Replay(&ops)).expect("run");
    let divergence = result.divergence.expect("the wrong file survived a cold run");
    assert_eq!((divergence.step, divergence.record.as_str()), (4, "manifest"));
    assert_eq!(result.full_observations, 5, "four observations passed without reading it");

    // The same run reading everything finds it at once.
    let full = bench.verdict("full", &subject, &ops).expect("full policy");
    assert_eq!(full.step, 0);

    // An operation that changes part of the file names it, and from then on
    // it is read: found at that step, not at the end.
    let victim = first_tracked_regular_file(&bench);
    let partial = vec![
        ops[0].clone(),
        Op::Append { path: victim, content: Content::text(7, 12) },
        ops[1].clone(),
        ops[2].clone(),
    ];
    let mut cfg = bench.config("cold-touched", subject);
    cfg.content = ContentPolicy::Cold;
    let result = run(&cfg, Plan::Replay(&partial)).expect("run");
    let divergence = result.divergence.expect("the wrong file survived a write to it");
    assert_eq!((divergence.step, divergence.record.as_str()), (2, "manifest"));
}

/// Faults must also be caught when git commands are in the mix, where a
/// commit or a reset could paper over a lost write.
#[test]
fn faults_are_caught_in_the_mixed_profile() {
    for (fault, seed) in
        [(Fault::DropWrite, 201), (Fault::LoseExec, 202), (Fault::StaleContent, 203)]
    {
        let bench = Bench::new();
        let cfg = bench.config("mixed", SubjectSpec::Faulty { fault });
        let result = run(&cfg, Plan::Generate { seed, steps: STEP_BOUND, profile: Profile::All })
            .expect("run");
        assert!(result.divergence.is_some(), "fault {} survived the mixed profile", fault.name());
    }
}
