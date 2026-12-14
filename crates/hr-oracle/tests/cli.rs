//! The command line: exit codes, files written, machine-readable output.

// Test helpers outside `#[test]` functions unwrap and panic like tests do.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::{Bench, PLAIN, REMOVE};
use hr_oracle::replay::ReplayFile;
use hr_oracle::tmp::TempDir;

fn oracle(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hr-oracle")).args(args).output().expect("spawn hr-oracle")
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("exit code")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn s(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

#[test]
fn usage_errors_exit_2() {
    assert_eq!(code(&oracle(&[])), 2);
    assert_eq!(code(&oracle(&["frobnicate"])), 2);
    assert_eq!(code(&oracle(&["run"])), 2, "run without --source");
    assert_eq!(code(&oracle(&["run", "--source", "/nonexistent/repo", "--commit", "main"])), 2);
    assert_eq!(code(&oracle(&["run", "--source", ".", "--no-such-flag"])), 2);
    assert_eq!(code(&oracle(&["run", "--source", ".", "--steps", "many"])), 2);
    assert_eq!(code(&oracle(&["run", "--source", ".", "--subject", "faulty:nope"])), 2);
    assert_eq!(code(&oracle(&["replay", "/nonexistent/file.json"])), 2);
    assert_eq!(code(&oracle(&["fixture"])), 2);

    let help = oracle(&["help"]);
    assert_eq!(code(&help), 0);
    assert!(stdout(&help).contains("EXIT CODES"));
}

#[test]
fn fixture_command_is_deterministic() {
    let tmp = TempDir::new("hr-oracle-cli-fixture").expect("temp dir");
    let make = |name: &str, seed: &str| {
        let dir = tmp.path().join(name);
        let out = oracle(&[
            "fixture",
            s(&dir),
            "--seed",
            seed,
            "--files",
            "24",
            "--commits",
            "5",
            "--json",
        ]);
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        serde_json::from_str::<serde_json::Value>(&stdout(&out)).expect("fixture json")
    };
    let a = make("a", "9");
    let b = make("b", "9");
    let c = make("c", "10");
    assert_eq!(a, b, "same seed, same repository");
    assert_ne!(a["head"], c["head"], "different seed, different history");
    let branches: Vec<&str> =
        a["branches"].as_array().expect("branches").iter().filter_map(|v| v.as_str()).collect();
    assert_eq!(
        branches,
        ["feature/clean", "feature/conflict", "feature/ff", "main", "release/old"]
    );

    // An existing, non-empty target is refused rather than overwritten.
    let again = oracle(&["fixture", s(&tmp.path().join("a")), "--seed", "9"]);
    assert_eq!(code(&again), 2);
    // Too few commits to build the diverging branches.
    let small = oracle(&["fixture", s(&tmp.path().join("d")), "--commits", "1"]);
    assert_eq!(code(&small), 2);
}

#[test]
fn run_replay_and_shrink_report_through_exit_codes() {
    let bench = Bench::new();
    let source = bench.source();

    // No divergence: exit 0, and the work directory holds no twins.
    let workdir = bench.path("ok-work");
    let ok = oracle(&[
        "run",
        "--source",
        s(&source),
        "--commit",
        "main",
        "--seed",
        "4",
        "--steps",
        "25",
        "--workdir",
        s(&workdir),
        "--json",
    ]);
    assert_eq!(code(&ok), 0, "{}", stderr(&ok));
    let summary: serde_json::Value = serde_json::from_str(&stdout(&ok)).expect("json");
    assert_eq!(summary["status"], "ok");
    assert_eq!(summary["steps_run"], 25);
    assert_eq!(summary["full_observations"], 26);
    assert_eq!(summary["outcome_comparisons"], 25);
    assert_eq!(summary["profile"], "all");
    assert!(summary["divergence"].is_null());
    assert!(summary["coverage"]["kinds"].as_object().is_some_and(|kinds| !kinds.is_empty()));
    assert_eq!(std::fs::read_dir(&workdir).expect("work dir").count(), 0, "work dir not empty");

    // A sparse cadence says how much was really compared, and progress and
    // the coverage table are there for a human who asks.
    let sparse = oracle(&[
        "run",
        "--source",
        s(&source),
        "--commit",
        "main",
        "--seed",
        "5",
        "--steps",
        "20",
        "--observe-every",
        "10",
        "--ops-profile",
        "files",
        "--progress",
        "10",
        "--stats",
    ]);
    assert_eq!(code(&sparse), 0, "{}", stderr(&sparse));
    let text = stdout(&sparse);
    assert!(
        text.starts_with(
            "OK seed=5 subject=plain: no divergence after 20 operations, \
             3 full observations and 20 operation outcomes compared\n"
        ),
        "{text}"
    );
    assert!(text.contains("\nkind ") && text.contains("\ncreate "), "{text}");
    assert_eq!(stderr(&sparse), "step 10 of 20\nstep 20 of 20\n");

    // --commit may be left out: the source's current branch is used.
    let implicit = oracle(&["run", "--source", s(&source), "--seed", "4", "--steps", "3"]);
    assert_eq!(code(&implicit), 0, "{}", stderr(&implicit));
    assert!(stdout(&implicit).starts_with("OK seed=4 subject=plain"), "{}", stdout(&implicit));

    // A faulty subject: exit 1, with a replay file and a shrunk replay file.
    let reports = bench.path("reports");
    let bad = oracle(&[
        "run",
        "--source",
        s(&source),
        "--commit",
        "main",
        "--seed",
        "8",
        "--steps",
        "300",
        "--subject",
        "faulty:lose-exec",
        "--ops-profile",
        "files",
        "--report-dir",
        s(&reports),
        "--shrink-runs",
        "40",
        "--json",
    ]);
    assert_eq!(code(&bad), 1, "{}", stderr(&bad));
    let summary: serde_json::Value = serde_json::from_str(&stdout(&bad)).expect("json");
    assert_eq!(summary["status"], "divergence");
    assert_eq!(summary["subject"], "faulty:lose-exec");
    assert_eq!(summary["seed"], 8);
    let replay_file = reports.join("seed-8.replay.json");
    let shrunk_file = reports.join("seed-8.shrunk.json");
    assert_eq!(summary["replay_file"], s(&replay_file));
    assert_eq!(summary["shrunk_file"], s(&shrunk_file));
    let replay = ReplayFile::load(&replay_file).expect("replay file");
    let shrunk = ReplayFile::load(&shrunk_file).expect("shrunk file");
    assert_eq!(summary["divergence"]["step"], replay.ops.len());
    assert!(shrunk.ops.len() <= replay.ops.len());

    // replay: the recorded divergence comes back, as text this time.
    let replayed = oracle(&["replay", s(&replay_file)]);
    assert_eq!(code(&replayed), 1, "{}", stderr(&replayed));
    let text = stdout(&replayed);
    assert!(text.starts_with("DIVERGENCE seed=8 subject=faulty:lose-exec step="), "{text}");
    assert!(text.contains("first differing observation:"), "{text}");

    // --keep-twins: the twins stay for inspection, their paths are printed,
    // and nothing is shrunk into the same work directory.
    let kept_work = bench.path("kept-work");
    let kept = oracle(&["replay", s(&replay_file), "--keep-twins", "--workdir", s(&kept_work)]);
    assert_eq!(code(&kept), 1, "{}", stderr(&kept));
    let text = stdout(&kept);
    assert!(text.contains("twins kept for inspection:"), "{text}");
    for twin in ["reference", "subject"] {
        let worktree = kept_work.join(twin).join("wt");
        assert!(worktree.join(".git").exists(), "{twin} twin was removed");
        assert!(text.contains(s(&std::fs::canonicalize(&worktree).expect("canonical"))), "{text}");
    }
    // Without a divergence there is nothing to keep.
    let clean_work = bench.path("clean-work");
    let clean = oracle(&[
        "replay",
        s(&shrunk_file),
        "--subject",
        "plain",
        "--keep-twins",
        "--workdir",
        s(&clean_work),
    ]);
    assert_eq!(code(&clean), 0, "{}", stderr(&clean));
    assert_eq!(std::fs::read_dir(&clean_work).expect("work dir").count(), 0);

    // replay against a healthy subject: the same operations pass.
    let healthy = oracle(&["replay", s(&shrunk_file), "--subject", "plain"]);
    assert_eq!(code(&healthy), 0, "{}", stderr(&healthy));

    // shrink: from the unshrunk recording to a file of our choosing.
    let out = bench.path("again.shrunk.json");
    let shrink =
        oracle(&["shrink", s(&replay_file), "--out", s(&out), "--shrink-runs", "40", "--json"]);
    assert_eq!(code(&shrink), 1, "{}", stderr(&shrink));
    let again = ReplayFile::load(&out).expect("shrunk again");
    assert_eq!(again.ops, shrunk.ops, "shrinking is deterministic");
    assert_eq!(again.shrunk_from, Some(replay.ops.len()));

    // shrink of something that does not diverge: nothing to do, exit 0.
    let nothing = oracle(&[
        "shrink",
        s(&shrunk_file),
        "--subject",
        "plain",
        "--out",
        s(&bench.path("none.json")),
    ]);
    assert_eq!(code(&nothing), 0, "{}", stderr(&nothing));
    assert!(!bench.path("none.json").exists());
}

/// The inline form of the command provider, and a provider that leaves the
/// worktree somewhere git does not recognise.
#[test]
fn inline_command_provider() {
    let bench = Bench::new();
    let source = bench.source();
    let create = "git init -q \"$HR_ORACLE_WORKTREE\" && cd \"$HR_ORACLE_WORKTREE\" && \
                  git fetch -q --update-head-ok \"$HR_ORACLE_SOURCE\" '+refs/heads/*:refs/heads/*' '+refs/tags/*:refs/tags/*' && \
                  git checkout -q \"$HR_ORACLE_COMMIT\" --";
    let ok = oracle(&[
        "run",
        "--source",
        s(&source),
        "--commit",
        "main",
        "--seed",
        "6",
        "--steps",
        "15",
        "--subject",
        "command",
        "--subject-create",
        create,
        "--subject-remove",
        "rm -rf \"$HR_ORACLE_WORKTREE\"",
    ]);
    assert_eq!(code(&ok), 0, "{}{}", stdout(&ok), stderr(&ok));
    assert!(stdout(&ok).starts_with("OK seed=6 subject=command"), "{}", stdout(&ok));

    // A provider that forgets the branches: caught at the first comparison.
    let lazy = "git init -q \"$HR_ORACLE_WORKTREE\" && cd \"$HR_ORACLE_WORKTREE\" && \
                git fetch -q --update-head-ok \"$HR_ORACLE_SOURCE\" '+refs/heads/main:refs/heads/main' && \
                git checkout -q main --";
    let bad = oracle(&[
        "run",
        "--source",
        s(&source),
        "--commit",
        "main",
        "--seed",
        "6",
        "--steps",
        "15",
        "--subject",
        "command",
        "--subject-create",
        lazy,
        "--subject-remove",
        "rm -rf \"$HR_ORACLE_WORKTREE\"",
        "--report-dir",
        s(&bench.path("lazy-reports")),
        "--shrink-runs",
        "5",
    ]);
    assert_eq!(code(&bad), 1, "{}{}", stdout(&bad), stderr(&bad));
    let text = stdout(&bad);
    assert!(text.contains("step=0"), "{text}");
    assert!(text.contains("first differing observation: refs"), "{text}");

    // A provider that cannot take its worktree down: exit 2, and the twin is
    // left where it is, in a temporary work directory too, because
    // something of the provider may still be attached there.
    let tmp = bench.path("tmp-for-stuck");
    std::fs::create_dir_all(&tmp).expect("tmp dir");
    let stuck = Command::new(env!("CARGO_BIN_EXE_hr-oracle"))
        .env("TMPDIR", &tmp)
        .args(["run", "--source", s(&source), "--commit", "main", "--steps", "2"])
        .args(["--subject", "command", "--subject-create", create])
        .args(["--subject-remove", "echo still mounted >&2; exit 4"])
        .output()
        .expect("spawn hr-oracle");
    assert_eq!(code(&stuck), 2, "{}{}", stdout(&stuck), stderr(&stuck));
    let err = stderr(&stuck);
    assert!(err.contains("still mounted") && err.contains("was not removed"), "{err}");
    let kept: Vec<_> = std::fs::read_dir(&tmp).expect("tmp").flatten().collect();
    assert_eq!(kept.len(), 1, "the temporary work directory was removed: {err}");
    assert!(kept[0].path().join("subject/wt/.git").is_dir(), "the subject worktree is gone");
    assert!(!kept[0].path().join("reference").exists());

    // Not a git worktree at all: an environment error, exit 2.
    let broken = oracle(&[
        "run",
        "--source",
        s(&source),
        "--commit",
        "main",
        "--steps",
        "3",
        "--subject",
        "command",
        "--subject-create",
        "mkdir -p \"$HR_ORACLE_WORKTREE\"",
        "--subject-remove",
        "rm -rf \"$HR_ORACLE_WORKTREE\"",
    ]);
    assert_eq!(code(&broken), 2, "{}{}", stdout(&broken), stderr(&broken));
    assert!(stderr(&broken).contains("not a git worktree"), "{}", stderr(&broken));
}

/// An observation command that fails the same way in both twins compares
/// nothing. With a git that lacks `for-each-ref --include-root-refs` (any
/// before 2.45) the refs record would be two equal failures, and a subject
/// with a moved branch would pass. That must be an environment error.
#[test]
fn a_git_whose_observation_commands_fail_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let bench = Bench::new();
    let real = Command::new("sh").args(["-c", "command -v git"]).output().expect("sh");
    let real = String::from_utf8(real.stdout).expect("utf-8").trim().to_owned();
    let wrapper = |name: &str, body: &str| {
        let path = bench.path(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\nexec \"{real}\" \"$@\"\n"))
            .expect("write wrapper");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    };
    // Says it is current, and fails the one option.
    let failing = wrapper(
        "failing-git",
        "for a in \"$@\"; do\n  if [ \"$a\" = --include-root-refs ]; then\n    \
         echo \"error: unknown option \\`include-root-refs'\" >&2\n    exit 129\n  fi\ndone",
    );
    // Says what it is: too old.
    let old =
        wrapper("old-git", "if [ \"$1\" = version ]; then echo 'git version 2.44.2'; exit 0; fi");

    let moved = "git update-ref refs/heads/feature/clean refs/heads/feature/clean~1";
    let run_with = |name: &str, git: Option<(&str, &Path)>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hr-oracle"));
        cmd.args(["run", "--source"]).arg(bench.source());
        cmd.args(["--commit", "main", "--seed", "3", "--steps", "25", "--shrink-runs", "0"]);
        cmd.arg("--workdir").arg(bench.path(name));
        cmd.arg("--report-dir").arg(bench.path(&format!("{name}-reports")));
        cmd.args(["--subject", "command", "--subject-remove", REMOVE]);
        cmd.arg("--subject-create").arg(format!("set -e\n{PLAIN}{moved}\n"));
        cmd.env_remove("HR_ORACLE_GIT");
        match git {
            Some(("env", git)) => {
                cmd.env("HR_ORACLE_GIT", git);
            }
            Some((_, git)) => {
                cmd.arg("--git").arg(git);
            }
            None => {}
        }
        let out = cmd.output().expect("spawn hr-oracle");
        (code(&out), stdout(&out), stderr(&out))
    };

    let (exit, out, _) = run_with("stock", None);
    assert_eq!(exit, 1, "ground truth: with a working for-each-ref the branch is seen\n{out}");
    assert!(out.contains("first differing observation: refs"), "{out}");

    for how in ["env", "flag"] {
        let (exit, out, err) = run_with(&format!("failing-{how}"), Some((how, &failing)));
        assert_eq!(exit, 2, "a failing observation command passed as a result:\n{out}{err}");
        assert!(err.contains("`refs` failed in the reference twin"), "{err}");
        assert!(err.contains("include-root-refs"), "{err}");
        assert!(!out.contains("OK"), "{out}");
    }
    let (exit, out, err) = run_with("old", Some(("flag", &old)));
    assert_eq!(exit, 2, "{out}{err}");
    assert!(err.contains("is git 2.44") && err.contains("needs 2.45"), "{err}");
    // Neither run left anything in its work directory.
    for name in ["failing-env", "failing-flag", "old"] {
        assert_eq!(std::fs::read_dir(bench.path(name)).expect("work dir").count(), 0, "{name}");
    }
}

fn oracle_with_env(args: &[&str], hostile: Option<&Path>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hr-oracle"));
    cmd.args(args);
    if let Some(dir) = hostile {
        cmd.env("HOME", dir)
            .env("XDG_CONFIG_HOME", dir.join("xdg"))
            .env("GIT_CONFIG_GLOBAL", dir.join(".gitconfig"))
            .env("GIT_CONFIG_SYSTEM", dir.join(".gitconfig"))
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
            .env("GIT_CONFIG_VALUE_0", "true")
            .env("GIT_CONFIG_KEY_1", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_1", dir.join("hooks"))
            .env("GIT_CONFIG_PARAMETERS", "'core.fsmonitor=true'")
            .env("GIT_TEMPLATE_DIR", dir.join("template"))
            .env("GIT_DIR", dir.join("no-such-git-dir"))
            .env("GIT_WORK_TREE", dir)
            .env("GIT_INDEX_FILE", dir.join("no-such-index"))
            .env("GIT_OBJECT_DIRECTORY", dir.join("no-such-objects"))
            .env("GIT_AUTHOR_DATE", "@1 +0000")
            .env("GIT_COMMITTER_DATE", "@1 +0000")
            .env("GIT_AUTHOR_NAME", "Mallory")
            .env("GIT_COMMITTER_EMAIL", "mallory@example.invalid")
            .env("GIT_TRACE", "1")
            .env("GIT_TRACE2", "1")
            .env("GIT_EDITOR", "false")
            .env("GIT_SEQUENCE_EDITOR", "false")
            .env("GIT_MERGE_AUTOEDIT", "yes")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_PROGRESS_DELAY", "0")
            .env("GIT_FLUSH", "1")
            .env("LC_ALL", "de_DE.UTF-8")
            .env("LANGUAGE", "de")
            .env("TZ", "Pacific/Kiritimati");
    }
    cmd.output().expect("spawn hr-oracle")
}

/// A hostile user configuration and environment must not reach the twins:
/// the recorded operations (which the generator derives from what stock git
/// reported in the reference) and the coverage counts are the same as in a
/// clean environment, and no hook of the hostile configuration ever ran.
#[test]
fn a_hostile_git_configuration_does_not_reach_the_twins() {
    use std::os::unix::fs::PermissionsExt;
    let bench = Bench::new();
    let hostile = bench.path("hostile-home");
    let marker = bench.path("hook-ran.marker");
    for dir in ["hooks", "template/hooks", "xdg/git"] {
        std::fs::create_dir_all(hostile.join(dir)).expect("mkdir");
    }
    let hook = format!("#!/bin/sh\necho ran >> '{}'\nexit 1\n", marker.display());
    for name in [
        "pre-commit",
        "commit-msg",
        "post-commit",
        "post-checkout",
        "pre-rebase",
        "post-merge",
        "pre-merge-commit",
        "prepare-commit-msg",
        "post-index-change",
        "reference-transaction",
        "fsmonitor-watchman",
    ] {
        for dir in ["hooks", "template/hooks"] {
            let path = hostile.join(dir).join(name);
            std::fs::write(&path, &hook).expect("write hook");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
    }
    let config = format!(
        "[core]\n\tfsmonitor = true\n\thooksPath = {hooks}\n\tautocrlf = true\n\
         \tuntrackedCache = true\n\tabbrev = 4\n\texcludesFile = {home}/ignore\n\
         \tattributesFile = {home}/attributes\n\tfileMode = false\n\tignoreCase = true\n\
         [user]\n\tname = Mallory\n\temail = mallory@example.invalid\n\tsigningkey = DEADBEEF\n\
         [commit]\n\tgpgsign = true\n\ttemplate = {home}/no-such-template\n\
         [tag]\n\tgpgsign = true\n\tforceSignAnnotated = true\n\
         [init]\n\ttemplateDir = {home}/template\n\tdefaultBranch = trunk\n\
         [gc]\n\tauto = 1\n[maintenance]\n\tauto = true\n\
         [merge]\n\tff = only\n\tconflictStyle = zdiff3\n[pull]\n\trebase = true\n\
         [rebase]\n\tautoStash = true\n\tautoSquash = true\n[rerere]\n\tenabled = true\n\
         [status]\n\tshowUntrackedFiles = no\n\tbranch = true\n\
         [diff]\n\trenames = copies\n\tnoprefix = true\n[index]\n\tversion = 4\n\
         [feature]\n\tmanyFiles = true\n[checkout]\n\tworkers = 8\n\
         [fetch]\n\tfsckObjects = true\n\tprune = true\n[color]\n\tui = always\n\
         [alias]\n\tstatus = !false\n\tcommit = !false\n",
        hooks = hostile.join("hooks").display(),
        home = hostile.display(),
    );
    std::fs::write(hostile.join(".gitconfig"), &config).expect("write config");
    std::fs::write(hostile.join("xdg/git/config"), &config).expect("write config");
    std::fs::write(hostile.join("xdg/git/ignore"), "*\n").expect("write ignore");
    std::fs::write(hostile.join("ignore"), "*\n").expect("write ignore");
    std::fs::write(hostile.join("attributes"), "* text eol=crlf\n").expect("write attributes");

    let source = bench.source();
    let run_once = |name: &str, hostile_dir: Option<&Path>| {
        let record = bench.path(&format!("{name}.replay.json"));
        let out = oracle_with_env(
            &[
                "run",
                "--source",
                s(&source),
                "--commit",
                "main",
                "--seed",
                "17",
                "--steps",
                "120",
                "--workdir",
                s(&bench.path(&format!("{name}-work"))),
                "--record",
                s(&record),
                "--json",
            ],
            hostile_dir,
        );
        assert_eq!(code(&out), 0, "{name}: {}{}", stdout(&out), stderr(&out));
        let summary: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
        let replay: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&record).expect("record"))
                .expect("replay json");
        (summary["coverage"].clone(), replay["ops"].clone())
    };
    let clean = run_once("clean", None);
    let attacked = run_once("hostile", Some(&hostile));
    assert_eq!(clean.1, attacked.1, "generated operations differ under a hostile environment");
    assert_eq!(clean.0, attacked.0, "coverage (failure counts and outcomes) differs");
    assert!(!marker.exists(), "a hook of the hostile configuration ran");
    // The run made commits, so hooks and signing had their chance.
    let kinds = &clean.0["kinds"];
    assert!(kinds.get("git_commit").is_some() || kinds.get("git_commit_all").is_some());
}
