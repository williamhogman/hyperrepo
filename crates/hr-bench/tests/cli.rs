//! The `hr-bench` binary, end to end: `run` on the plain control arm of
//! a small seeded repository, then `gate` on what the run wrote.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::path::Path;
use std::process::{Command, Output};

use hr_bench::result::{Arm, Kind};
use hr_bench::{BenchResult, workload::ids};
use support::Fixture;

fn hr_bench(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hr-bench")).args(args).output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn data(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

#[test]
fn list_prints_every_id() {
    let output = hr_bench(&["list"]);
    assert!(output.status.success());
    let listed = text(&output.stdout);
    assert_eq!(listed.lines().collect::<Vec<_>>(), ids::ALL);
    // No command, or an unknown one, is a usage error.
    assert_eq!(hr_bench(&[]).status.code(), Some(2));
    assert_eq!(hr_bench(&["frobnicate"]).status.code(), Some(2));
}

#[test]
fn run_writes_results_the_gate_reads() {
    let fixture = Fixture::new("cli");
    let control = fixture.control_dir();
    let json = fixture.tmp.path().join("results.json");
    let (source, control, json, rg) = (
        fixture.source.to_string_lossy().into_owned(),
        control.to_string_lossy().into_owned(),
        json.to_string_lossy().into_owned(),
        data("tools/rg"),
    );
    let common = [
        "run",
        "--source",
        &source,
        "--control-dir",
        &control,
        "--commit",
        "main",
        "--build-commit",
        "cli-test",
        "--rg",
        &rg,
        "--strace",
        "/no/such/strace",
        "--costly-samples",
        "2",
        "--status-samples",
        "2",
        "--crawl-samples",
        "2",
    ];

    // Counters are recorded whatever the load; wall-clock results only
    // on a quiet machine, or labelled. The host's load is not the
    // test's to know, so the run asks for labelled ones.
    let mut args = common.to_vec();
    args.extend(["--indicative", "--json", &json, "status-clean", "rg-warm", "write-path"]);
    let output = hr_bench(&args);
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.lines().all(|line| line.starts_with("RESULT ")), "{stdout}");
    assert!(stdout.contains("RESULT git.status.lstat "), "{stdout}");
    assert!(stdout.contains("RESULT crawl.wall_ms "), "{stdout}");
    // The plain arm has no daemon: the workload says so and the run
    // goes on.
    assert!(stderr.contains("NOTE write-path on plain: skipped, it has no daemon"), "{stderr}");
    assert!(!stderr.contains("REFUSED") && !stderr.contains("FAILED"), "{stderr}");
    // No strace here: the directory count is absent, not zero.
    assert!(!stdout.contains("git.status.opendir"), "{stdout}");

    let results: Vec<BenchResult> =
        serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    assert_eq!(results.len(), stdout.lines().count());
    assert!(results.iter().all(|result| result.arm == Arm::PlainExt4));
    assert!(results.iter().all(|result| result.commit == "cli-test"));
    assert!(results.iter().all(|result| result.command.starts_with("hr-bench run --source ")));
    assert!(results.iter().any(|result| result.kind == Kind::WallClock));
    for result in &results {
        result.validate().unwrap();
    }
    // Nothing is left in the control directory.
    assert_eq!(support::leftovers(&fixture.control_dir()), Vec::<std::path::PathBuf>::new());

    // The real contract enforces nothing yet: the gate reports and
    // passes.
    let contract = concat!(env!("CARGO_MANIFEST_DIR"), "/../../bench/budgets.toml");
    let gate = hr_bench(&["gate", "--budgets", contract, "--results", &json]);
    assert_eq!(gate.status.code(), Some(0), "{}", text(&gate.stderr));
    assert!(text(&gate.stdout).contains("B-STATUS-LSTAT: Unchecked (Target)"));
    // An enforced budget without a hyperrepo result fails the change:
    // a run of the control arms alone cannot pass for the product.
    let sample = data("budgets.toml");
    let gate = hr_bench(&["gate", "--budgets", &sample, "--results", &json]);
    assert_eq!(gate.status.code(), Some(1));
    assert!(text(&gate.stdout).contains("B-SAMPLE-ROUNDTRIPS: Missing"));
    // A results file that is not there is a failure of the harness.
    let gate = hr_bench(&["gate", "--budgets", &sample, "--results", "/no/such/results.json"]);
    assert_eq!(gate.status.code(), Some(2));

    // A workload that cannot run fails loudly, the others still run,
    // and the exit status says so.
    let mut args = common.to_vec();
    args.extend(["--indicative", "git-opendir", "status-clean"]);
    let output = hr_bench(&args);
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("FAILED git-opendir: unsupported here"));
    assert!(text(&output.stdout).contains("RESULT git.status.lstat "));
    assert_eq!(support::leftovers(&fixture.control_dir()), Vec::<std::path::PathBuf>::new());

    // A mistake on the command line starts nothing.
    let mut args = common.to_vec();
    args.push("no-such-workload");
    let output = hr_bench(&args);
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("unknown workload"));
}
