//! `hr-bench`: run reference workloads and gate on budgets.
//!
//! ```text
//! hr-bench gate --budgets <budgets.toml> --results <results.json> [--tier every-change]
//! hr-bench run --source <bare repo> --control-dir <dir> [options] <workload id>... | all
//! hr-bench list
//! ```
//!
//! `run` prints one `RESULT` line per result on stdout; `--json <file>`
//! also writes them as the JSON array `gate` reads. A result that broke
//! a rule is printed as `REFUSED` on stderr and not recorded; a subject
//! a workload does not apply to, or a process without counters, as
//! `NOTE`; a workload that failed as `FAILED`, and the others still run. `hr_bench::cli` lists the
//! options. `run` exits 0 when every workload ran and 2 when one failed
//! or the rig could not be opened.
//!
//! `gate` exits 0 when no enforced budget of the tier is exceeded or
//! missing a result, 1 when one is, and 2 when the harness itself
//! failed. The budgets file is `bench/budgets.toml`.

use std::path::PathBuf;
use std::process::{Command, ExitCode};

use anyhow::Context;
use hr_bench::budget::Tier;
use hr_bench::workload::{self, Rig};
use hr_bench::{BenchResult, Budgets, cli};

fn gate(args: &[String]) -> anyhow::Result<bool> {
    let value = |name: &str| {
        args.iter().position(|arg| arg == name).and_then(|at| args.get(at + 1)).map(PathBuf::from)
    };
    let budgets_path = value("--budgets").context("gate needs --budgets <budgets.toml>")?;
    let results_path = value("--results").context("gate needs --results <results.json>")?;
    let tier = match value("--tier").as_deref().and_then(|tier| tier.to_str()) {
        None | Some("every-change") => Tier::EveryChange,
        Some("on-demand") => Tier::OnDemand,
        Some("milestone") => Tier::Milestone,
        Some(other) => anyhow::bail!("unknown tier {other:?}"),
    };
    let budgets =
        Budgets::parse(&std::fs::read_to_string(&budgets_path).context("read the budgets")?)?;
    let results: Vec<BenchResult> =
        serde_json::from_str(&std::fs::read_to_string(&results_path).context("read the results")?)
            .context("parse the results")?;
    let (verdicts, failed) = budgets.gate(tier, &results);
    for (id, verdict) in &verdicts {
        println!("{id}: {verdict:?} ({:?})", budgets.budget[id].state);
    }
    Ok(failed)
}

/// The commit of the repository the command runs in: the build under
/// test, when the caller did not name one.
fn build_commit() -> anyhow::Result<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .context("run git to find the commit under test")?;
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    anyhow::ensure!(
        output.status.success() && !commit.is_empty(),
        "not in a git repository: name the commit under test with --build-commit"
    );
    Ok(commit)
}

/// Run the workloads. Returns whether any failed.
fn run(args: &[String]) -> anyhow::Result<bool> {
    let command = format!("hr-bench run {}", args.join(" "));
    let mut run = cli::parse_run(args, &command)?;
    if run.rig.build_commit.is_empty() {
        run.rig.build_commit = build_commit()?;
    }
    let rig = Rig::open(run.rig).context("open the rig")?;
    let mut results = Vec::new();
    let mut failed = false;
    for id in &run.workloads {
        match workload::by_id(id).and_then(|workload| workload.run(&rig)) {
            Ok(report) => {
                for result in &report.results {
                    println!("{}", result.result_line());
                }
                for refused in &report.refused {
                    eprintln!("REFUSED {refused}");
                }
                for note in &report.notes {
                    eprintln!("NOTE {note}");
                }
                results.extend(report.results);
            }
            Err(error) => {
                failed = true;
                eprintln!("FAILED {id}: {error}");
            }
        }
    }
    let closed = rig.close();
    if let Some(path) = &run.json {
        let text = serde_json::to_string_pretty(&results).context("encode the results")?;
        std::fs::write(path, text).with_context(|| format!("write {}", path.display()))?;
    }
    closed.context("tear the rig down")?;
    Ok(failed)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let harness_failed = |error: anyhow::Error| {
        eprintln!("hr-bench: {error:#}");
        ExitCode::from(2)
    };
    match args.first().map(String::as_str) {
        Some("gate") => match gate(&args[1..]) {
            Ok(false) => ExitCode::SUCCESS,
            Ok(true) => ExitCode::from(1),
            Err(error) => harness_failed(error),
        },
        Some("list") => {
            for id in workload::ids::ALL {
                println!("{id}");
            }
            ExitCode::SUCCESS
        }
        Some("run") => match run(&args[1..]) {
            Ok(false) => ExitCode::SUCCESS,
            Ok(true) => ExitCode::from(2),
            Err(error) => harness_failed(error),
        },
        _ => {
            eprintln!(
                "usage: hr-bench gate --budgets <file> --results <file> [--tier <tier>]\n       \
                 hr-bench run --source <bare repo> --control-dir <dir> [options] <workload>... | all\n       \
                 hr-bench list"
            );
            ExitCode::from(2)
        }
    }
}
