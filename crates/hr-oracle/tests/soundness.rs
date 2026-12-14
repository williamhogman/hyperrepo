//! Soundness: a subject that differs from a plain checkout must be reported.
//!
//! Every test here mutates a subject that is otherwise a plain checkout, or
//! gives it one defect. Where the difference is not obvious, the test first
//! proves it with stock git or plain system calls (the ground truth), and
//! then requires the oracle to report a divergence. Subjects are built with
//! the command provider.
//!
//! Most of these started as demonstrations of holes found in review: each
//! was a subject the oracle passed. They stay as the proof that the holes
//! are closed.

// Test helpers outside `#[test]` functions unwrap and panic like tests do.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::os::unix::fs::MetadataExt;

use common::{Bench, Live, assert_work_directory_empty, command_subject, mutated};
use hr_oracle::generator::Profile;
use hr_oracle::gitenv::GitOutput;
use hr_oracle::ops::{Content, GitOp, Op};
use hr_oracle::runner::{Plan, run};
use hr_oracle::twin::Twin;

/// A tracked regular file every fixture has.
const VICTIM: &str = "shared/clean-main.txt";

fn text(out: &GitOutput) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The untracked entries of a porcelain v2 status, one per line.
fn untracked(status: &str) -> Vec<&str> {
    status.lines().filter(|l| l.starts_with("? ")).collect()
}

#[test]
fn extra_empty_directory_is_caught() {
    let bench = Bench::new();
    // Git does not see an empty directory at all; only the manifest can.
    let d = bench
        .verdict("run", &mutated("mkdir zz-empty apps/zz-empty"), &[])
        .expect("an extra empty directory must be reported");
    assert_eq!((d.step, d.record.as_str()), (0, "manifest"), "{}", d.detail);
    assert!(d.detail.contains("dir zz-empty"), "{}", d.detail);
}

#[test]
fn symlink_retarget_of_equal_length_is_caught() {
    let bench = Bench::new();
    // `apps-link -> apps` becomes `apps-link -> docs`: same length, same
    // kind of target. A tracked link: git notices through the blob id.
    let tracked = "test \"$(readlink apps-link)\" = apps\nrm apps-link\nln -s docs apps-link";
    let d = bench.verdict("tracked", &mutated(tracked), &[]).expect("tracked link");
    assert_eq!(d.step, 0);

    // An untracked link retargeted behind the oracle's back between two
    // observations: status prints the same `? ln` line, so the manifest has
    // to carry it.
    let settle = "if [ -L zz-ln ] && [ -e zz-marker ]; then rm zz-ln; ln -s docs zz-ln; fi";
    let subject = command_subject("", Some(settle), &[]);
    let ops = [
        Op::Symlink { path: "zz-ln".into(), target: "apps".into() },
        Op::Create { path: "zz-marker".into(), content: Content::text(1, 8) },
    ];
    let d = bench.verdict("untracked", &subject, &ops).expect("untracked link");
    assert_eq!((d.step, d.record.as_str()), (2, "manifest"), "{}", d.detail);
    assert!(d.detail.contains("zz-ln -> docs"), "{}", d.detail);
}

#[test]
fn changes_inside_an_ignored_directory_are_caught() {
    let bench = Bench::new();
    let ops = [
        Op::Create { path: "build/out1.o".into(), content: Content::text(1, 20) },
        Op::Create { path: "build/out2.o".into(), content: Content::text(2, 20) },
    ];
    // The subject loses one of two ignored files. With `--untracked-files=all
    // --ignored` git lists ignored files one by one, so status sees it.
    let dropped =
        command_subject("", Some("if [ -e build/out2.o ]; then rm -f build/out1.o; fi"), &[]);
    let d = bench.verdict("dropped", &dropped, &ops).expect("dropped ignored file");
    assert_eq!((d.step, d.record.as_str()), (2, "status-ignored"), "{}", d.detail);
    assert!(d.detail.contains("build/out1.o"), "{}", d.detail);

    // The subject serves other bytes of the same length for an ignored file.
    // Git never reads ignored files, so only the manifest can tell.
    let stale = "if [ -e build/out2.o ]; then printf XXXX | dd of=build/out1.o conv=notrunc 2>/dev/null; fi";
    let d = bench
        .verdict("stale", &command_subject("", Some(stale), &[]), &ops)
        .expect("stale ignored file");
    assert_eq!((d.step, d.record.as_str()), (2, "manifest"), "{}", d.detail);
    assert!(d.detail.contains("build/out1.o"), "{}", d.detail);
}

#[test]
fn stale_stash_is_caught() {
    let bench = Bench::new();
    let stash = format!("echo stale >> {VICTIM}\ngit stash push -q");
    let d = bench.verdict("run", &mutated(&stash), &[]).expect("stale stash");
    assert_eq!((d.step, d.record.as_str()), (0, "refs"), "{}", d.detail);
    assert!(d.detail.contains("refs/stash"), "{}", d.detail);
}

#[test]
fn wrong_refs_are_caught() {
    let bench = Bench::new();
    let d = bench
        .verdict("remote", &mutated("git update-ref refs/remotes/origin/main HEAD~1"), &[])
        .expect("extra remote-tracking ref");
    assert_eq!((d.step, d.record.as_str()), (0, "refs"), "{}", d.detail);
    assert!(d.detail.contains("refs/remotes/origin/main"), "{}", d.detail);

    // A branch other than the current one, moved back by one commit.
    let moved = mutated("git update-ref refs/heads/feature/clean refs/heads/feature/clean~1");
    let d = bench.verdict("branch", &moved, &[]).expect("moved branch");
    assert_eq!((d.step, d.record.as_str()), (0, "refs"), "{}", d.detail);

    // A pseudo ref left behind by the provider, as `git worktree add` does.
    let d = bench
        .verdict("pseudo", &mutated("git update-ref ORIG_HEAD HEAD"), &[])
        .expect("pseudo ref");
    assert_eq!((d.step, d.record.as_str()), (0, "refs"), "{}", d.detail);
    assert!(d.detail.contains("ORIG_HEAD"), "{}", d.detail);
}

/// A provider may keep refs of its own when the run says so, and only then.
#[test]
fn ignored_ref_prefixes_hide_exactly_what_they_name() {
    let bench = Bench::new();
    let subject = mutated("git update-ref refs/hr/base HEAD\ngit update-ref refs/hrx/other HEAD~1");
    let mut cfg = bench.config("run", subject.clone());
    cfg.ignored_ref_prefixes = vec!["refs/hr/".into()];
    let d = run(&cfg, Plan::Replay(&[])).expect("run").divergence.expect("the other ref");
    assert_eq!(d.record, "refs");
    assert!(d.detail.contains("refs/hrx/other") && !d.detail.contains("refs/hr/base"));

    let mut cfg = bench.config("both", subject);
    cfg.ignored_ref_prefixes = vec!["refs/hr/".into(), "refs/hrx/".into()];
    let ops = [Op::Git(GitOp::Tag { name: "t".into(), annotated: false })];
    assert_eq!(run(&cfg, Plan::Replay(&ops)).expect("run").divergence, None);
}

/// Index entries whose stat data does not match the files, content being
/// right: what a wrongly provisioned index looks like. `git diff-index
/// --quiet HEAD`, the usual "is the tree dirty" check of scripts, says
/// dirty in the subject and clean in a plain checkout, and git has to read
/// every file to find out it is not. The observation must look before its
/// own `git status` refreshes the index and repairs the evidence.
#[test]
fn stat_dirty_index_is_seen_before_the_observation_repairs_it() {
    let bench = Bench::new();
    let subject = mutated("git ls-files -z | xargs -0 touch -h -t 202001010000");
    let mut live = Live::new(&bench, "live", &subject);

    let dirty = ["diff-index", "--quiet", "HEAD", "--"];
    let (r, s) = live.ask(&dirty);
    assert_eq!((r.code, s.code), (0, 1), "ground truth: the subject's index is stat-dirty");
    let (r, s) = live.ask(&["diff-files", "--name-only"]);
    assert_eq!(text(&r).lines().count(), 0);
    assert!(text(&s).lines().count() > 40, "{}", text(&s));

    let seen = live.compare().expect("the stat-dirty index must be reported");
    assert_eq!(seen.record, "index-stat", "{}", seen.detail);
    assert!(seen.detail.contains("only in subject"), "{}", seen.detail);
    // The status forms agree, as they should: content is unchanged.
    assert!(seen.also.iter().all(|r| !r.starts_with("status")), "{:?}", seen.also);
    // The observation did refresh the subject afterwards, as any status does.
    let (r, s) = live.ask(&dirty);
    assert_eq!((r.code, s.code), (0, 0));
    drop(live);

    let d = bench.verdict("run", &subject, &[]).expect("reported by a run");
    assert_eq!((d.step, d.record.as_str()), (0, "index-stat"), "{}", d.detail);
}

/// An index entry flagged assume-unchanged or skip-worktree while the file
/// is present and identical. Git stops looking at that path, so nothing
/// differs until an operation edits exactly that path, which on a large
/// tree is practically never. The flags themselves must be compared.
#[test]
fn index_entry_flags_are_compared_before_any_operation() {
    let bench = Bench::new();
    for (name, flag, tag) in
        [("assume", "--assume-unchanged", "h "), ("skip", "--skip-worktree", "S ")]
    {
        let subject = mutated(&format!("git update-index {flag} -- {VICTIM}"));
        let mut live = Live::new(&bench, &format!("live-{name}"), &subject);
        let (r, s) = live.ask(&["ls-files", "-v", "--", VICTIM]);
        assert_eq!(text(&r), format!("H {VICTIM}\n"));
        assert_eq!(text(&s), format!("{tag}{VICTIM}\n"), "ground truth: the flag is set");

        let at_start = live.compare().unwrap_or_else(|| panic!("{flag} passed at step 0"));
        assert_eq!(at_start.record, "ls-files-stage", "{}", at_start.detail);
        assert!(at_start.detail.contains(VICTIM), "{}", at_start.detail);
        // Operations on other paths do not hide it.
        let elsewhere = live.apply(&Op::Append {
            path: "shared/conflict.txt".into(),
            content: Content::text(3, 12),
        });
        assert!(elsewhere.is_some_and(|d| d.record == "ls-files-stage"));
        drop(live);

        let d = bench.verdict(&format!("run-{name}"), &subject, &[]).expect("reported by a run");
        assert_eq!((d.step, d.record.as_str()), (0, "ls-files-stage"), "{}", d.detail);
    }

    // Both flags at once, with operations that leave the flagged paths alone.
    let both = mutated(
        "git update-index --assume-unchanged shared/conflict.txt\n\
         git update-index --skip-worktree shared/clean-main.txt",
    );
    let ops = [
        Op::Create { path: "other.txt".into(), content: Content::text(1, 40) },
        Op::Git(GitOp::AddAll),
        Op::Git(GitOp::Commit { message: "other".into() }),
        Op::Git(GitOp::Status),
    ];
    let d = bench.verdict("both", &both, &ops).expect("both flags");
    assert_eq!(d.step, 0);
}

/// The hook answers honestly for tracked files and never names a directory
/// whose entries changed, so git's untracked cache goes stale: the second
/// clause of the no-blindness invariant. A status with `--untracked-files`
/// on the command line bypasses the cache, so only the default mode and the
/// configured "all" mode can see it. The evidence is collected by the
/// subject itself, independently of what the oracle compares.
#[test]
fn stale_untracked_cache_is_caught_in_the_files_profile() {
    let bench = Bench::new();
    let evidence = bench.path("evidence");
    std::fs::create_dir_all(&evidence).unwrap();
    // Honest about tracked paths (everything whose stat differs from the
    // index, asked of git itself with the monitor off), silent about
    // directories. The untracked cache is primed as any default-mode status
    // would prime it.
    let setup = "cat > \"$HR_ORACLE_SCRATCH/fsmonitor.sh\" <<'EOF'\n\
                 #!/bin/sh\n\
                 printf 'review\\0'\n\
                 exec git -c core.fsmonitor=false diff-files --name-only -z\n\
                 EOF\n\
                 chmod +x \"$HR_ORACLE_SCRATCH/fsmonitor.sh\"\n\
                 git config core.fsmonitor \"$HR_ORACLE_SCRATCH/fsmonitor.sh\"\n\
                 git config core.fsmonitorHookVersion 2\n\
                 git config core.untrackedCache true\n\
                 git status >/dev/null";
    // Before each observation, compare what the two cache-consulting forms
    // of status say in the subject with what they say in the same worktree
    // under stock settings, and keep the first pair that differs. No query
    // takes a lock, so looking changes nothing.
    let settle = "E=\"$REVIEW_EVIDENCE\"\n\
                  export GIT_OPTIONAL_LOCKS=0\n\
                  { git status --porcelain=v2; \
                  git -c status.showUntrackedFiles=all status --porcelain=v2; } > \"$E/subject.txt\"\n\
                  { git -c core.fsmonitor=false -c core.untrackedCache=false status --porcelain=v2; \
                  git -c core.fsmonitor=false -c core.untrackedCache=false \
                  -c status.showUntrackedFiles=all status --porcelain=v2; } > \"$E/stock.txt\"\n\
                  if cmp -s \"$E/subject.txt\" \"$E/stock.txt\"; then echo same >> \"$E/log\"; else\n\
                  echo differ >> \"$E/log\"\n\
                  if [ ! -e \"$E/first-subject.txt\" ]; then cp \"$E/subject.txt\" \"$E/first-subject.txt\"; \
                  cp \"$E/stock.txt\" \"$E/first-stock.txt\"; fi\n\
                  fi";
    let evidence_dir = evidence.to_string_lossy().into_owned();
    let subject = command_subject(setup, Some(settle), &[("REVIEW_EVIDENCE", &evidence_dir)]);

    // File operations only: no generated `git status` can help.
    let cfg = bench.config("run", subject);
    let result =
        run(&cfg, Plan::Generate { seed: 104, steps: 120, profile: Profile::Files }).expect("run");
    assert_work_directory_empty(&cfg.workdir);

    let log = std::fs::read_to_string(evidence.join("log")).unwrap();
    assert_eq!(log.lines().last(), Some("differ"), "ground truth: the subject was blind\n{log}");
    let said = std::fs::read_to_string(evidence.join("first-subject.txt")).unwrap();
    let stock = std::fs::read_to_string(evidence.join("first-stock.txt")).unwrap();
    assert_ne!(untracked(&said), untracked(&stock), "the difference is in the untracked entries");

    let d = result.divergence.expect("a stale untracked cache must be reported");
    // At the very observation where the subject first went wrong.
    assert_eq!(log.lines().count() as u64, d.step + 1, "{log}");
    // Through a form of status that consults the cache, and through nothing
    // that does not.
    assert!(
        d.involves("status-default") || d.involves("status-config-all"),
        "{} {:?}\n{}",
        d.record,
        d.also,
        d.detail
    );
    for record in ["index-stat", "status-ignored", "diff", "manifest"] {
        assert!(!d.involves(record), "{record} differs: {:?}", d.also);
    }
}

/// The same class with a hook that names nothing at all, and only untracked
/// files created: the tracked half of the hook's blindness stays out of the
/// picture.
#[test]
fn default_mode_status_blindness_is_caught() {
    let bench = Bench::new();
    let evidence = bench.path("evidence");
    std::fs::create_dir_all(&evidence).unwrap();
    let setup = "printf '#!/bin/sh\\nprintf \"blind\\\\0\"\\n' > \"$HR_ORACLE_SCRATCH/hook.sh\"\n\
                 chmod +x \"$HR_ORACLE_SCRATCH/hook.sh\"\n\
                 git config core.untrackedCache true\n\
                 git config core.fsmonitor \"$HR_ORACLE_SCRATCH/hook.sh\"\n\
                 git config core.fsmonitorHookVersion 2\n\
                 git status >/dev/null\n\
                 git status >/dev/null";
    // What stock git says in the subject just before each observation.
    let settle = "GIT_OPTIONAL_LOCKS=0 git status --porcelain=v2 > \"$EVIDENCE/default-mode.txt\"\n\
                  GIT_OPTIONAL_LOCKS=0 git status --porcelain=v2 --untracked-files=all \
                  > \"$EVIDENCE/observed-mode.txt\"";
    let evidence_dir = evidence.to_string_lossy().into_owned();
    let subject = command_subject(setup, Some(settle), &[("EVIDENCE", &evidence_dir)]);
    let ops = [
        Op::Create { path: "new-file.txt".into(), content: Content::text(1, 40) },
        Op::Create { path: "docs/new-file.md".into(), content: Content::text(2, 40) },
        Op::Create { path: "new-dir/deep/file.rs".into(), content: Content::text(3, 40) },
    ];
    let d = bench.verdict("run", &subject, &ops).expect("a blind default-mode status");
    assert_eq!(d.step, 1, "{}", d.detail);
    assert!(d.involves("status-default"), "{} {:?}", d.record, d.also);

    // The subject was blind where it matters and nowhere else.
    let default_mode = std::fs::read_to_string(evidence.join("default-mode.txt")).unwrap();
    let observed_mode = std::fs::read_to_string(evidence.join("observed-mode.txt")).unwrap();
    assert_eq!(default_mode, "", "ground truth: default mode hides the new file");
    assert!(observed_mode.contains("? new-file.txt"), "{observed_mode}");
}

/// A worktree file that is a hard link to a file outside the worktree, as a
/// provider that builds worktrees with `cp -al` from a shared cache would
/// make it. A write in place then changes the cache.
#[test]
fn hard_link_to_a_file_outside_the_worktree_is_caught() {
    let bench = Bench::new();
    let link_out = format!(
        "cp -p {VICTIM} \"$HR_ORACLE_SCRATCH/shared-blob\"\n\
         ln -f \"$HR_ORACLE_SCRATCH/shared-blob\" {VICTIM}\n\
         git update-index -q --refresh"
    );
    let subject = mutated(&link_out);
    let mut live = Live::new(&bench, "live", &subject);
    let links = |twin: &Twin| std::fs::metadata(twin.worktree.join(VICTIM)).unwrap().nlink();
    assert_eq!((links(&live.reference), links(&live.subject)), (1, 2), "ground truth");
    let outside = live.subject.worktree.parent().unwrap().join("scratch/shared-blob");
    let before = std::fs::read(&outside).unwrap();

    let at_start = live.compare().expect("the link count must be reported");
    assert_eq!(at_start.record, "manifest", "{}", at_start.detail);
    assert!(at_start.detail.contains(VICTIM), "{}", at_start.detail);
    let after_write =
        live.apply(&Op::Append { path: VICTIM.into(), content: Content::text(9, 16) });
    // The write went through the link into the file outside the worktree.
    assert_ne!(std::fs::read(&outside).unwrap(), before, "ground truth: the write escaped");
    assert!(after_write.is_some());
    drop(live);

    let d = bench.verdict("run", &subject, &[]).expect("reported by a run");
    assert_eq!((d.step, d.record.as_str()), (0, "manifest"), "{}", d.detail);
}
