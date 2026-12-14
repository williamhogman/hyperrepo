//! The command line of `hr-bench run`.
//!
//! ```text
//! hr-bench run --source <bare repo> --control-dir <dir> [options] <workload id>... | all
//!
//!   --commit <rev>             the reference commit (default HEAD of the source)
//!   --btrfs-dir <dir>          a directory on a btrfs volume: adds the btrfs snapshot arm
//!   --agent-socket <path>      the agent socket of a hyperrepo stack: adds the hyperrepo arm
//!   --agent-pid <pid>          the agent's process id, for create-syscalls
//!   --subject <spec.toml>      a further subject described by commands (repeatable)
//!   --build-commit <id>        the hyperrepo commit under test (default: HEAD of the
//!                              repository the command runs in)
//!   --json <file>              also write the results as a JSON array, for `hr-bench gate`
//!   --indicative               keep wall-clock results taken on a loaded machine, labelled
//!   --quiet-wait <seconds>     wait this long for a quiet machine before each workload
//!   --drop-caches              allow dropping the machine's caches (fresh-crawl, root)
//!   --samples, --costly-samples, --status-samples, --crawl-samples, --fixed-point-passes,
//!   --parallel-worktrees, --aged-distance, --dirty-mib, --density-live, --density-burst,
//!   --edits, --session-rounds <n>
//!   --concurrency, --crawl-threads, --distances <n,n,...>
//!   --size-commit <label>=<rev>   a tree of another size, for create-syscalls (repeatable)
//!   --fresh-commit, --prewarm-commit, --miss-commit <rev>
//!   --git, --rg, --find, --strace <program>
//! ```
//!
//! Every option has one spelling and takes one value, except the three
//! flags. An unknown option is an error, not a default.

use std::path::PathBuf;
use std::time::Duration;

use crate::BenchError;
use crate::measure::Tools;
use crate::workload::{Params, RigConfig, ids};

/// A parsed `hr-bench run`.
#[derive(Debug, Clone, PartialEq)]
pub struct RunArgs {
    /// The rig to open. `build_commit` is empty when none was given.
    pub rig: RigConfig,
    /// The workloads to run, in order.
    pub workloads: Vec<String>,
    /// Where to write the results as JSON.
    pub json: Option<PathBuf>,
}

fn invalid(message: String) -> BenchError {
    BenchError::Invalid(message)
}

fn number(option: &str, value: &str) -> Result<u32, BenchError> {
    value.parse().map_err(|_| invalid(format!("{option} takes a number, not {value:?}")))
}

fn numbers(option: &str, value: &str) -> Result<Vec<u32>, BenchError> {
    let list: Vec<u32> =
        value.split(',').map(|part| number(option, part.trim())).collect::<Result<_, _>>()?;
    if list.contains(&0) {
        return Err(invalid(format!("{option} takes numbers above zero")));
    }
    Ok(list)
}

/// Parse the arguments after `run`. `command` is the whole command
/// line, recorded in every result.
pub fn parse_run(args: &[String], command: &str) -> Result<RunArgs, BenchError> {
    let mut source = None;
    let mut control_dir = None;
    let mut rig = RigConfig {
        source: PathBuf::new(),
        commit: "HEAD".to_owned(),
        control_dir: PathBuf::new(),
        btrfs_dir: None,
        agent_socket: None,
        agent_pid: None,
        subject_specs: Vec::new(),
        build_commit: String::new(),
        command: command.to_owned(),
        tools: Tools::default(),
        params: Params::default(),
        indicative: false,
        quiet_wait: Duration::ZERO,
        machine: None,
    };
    let mut workloads = Vec::new();
    let mut json = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if !arg.starts_with("--") {
            if arg == "all" {
                workloads.extend(ids::ALL.iter().map(|id| (*id).to_owned()));
            } else if ids::ALL.contains(&arg.as_str()) {
                workloads.push(arg.clone());
            } else {
                return Err(invalid(format!(
                    "unknown workload {arg:?}; `hr-bench list` prints the ids"
                )));
            }
            continue;
        }
        match arg.as_str() {
            "--indicative" => {
                rig.indicative = true;
                continue;
            }
            "--drop-caches" => {
                rig.params.drop_caches = true;
                continue;
            }
            _ => {}
        }
        let value = iter.next().ok_or_else(|| invalid(format!("{arg} needs a value")))?;
        let params = &mut rig.params;
        match arg.as_str() {
            "--source" => source = Some(PathBuf::from(value)),
            "--control-dir" => control_dir = Some(PathBuf::from(value)),
            "--commit" => rig.commit.clone_from(value),
            "--btrfs-dir" => rig.btrfs_dir = Some(PathBuf::from(value)),
            "--agent-socket" => rig.agent_socket = Some(PathBuf::from(value)),
            "--agent-pid" => rig.agent_pid = Some(number(arg, value)?),
            "--subject" => rig.subject_specs.push(PathBuf::from(value)),
            "--build-commit" => rig.build_commit.clone_from(value),
            "--json" => json = Some(PathBuf::from(value)),
            "--quiet-wait" => rig.quiet_wait = Duration::from_secs(u64::from(number(arg, value)?)),
            "--samples" => params.samples = number(arg, value)?,
            "--costly-samples" => params.costly_samples = number(arg, value)?,
            "--status-samples" => params.status_samples = number(arg, value)?,
            "--crawl-samples" => params.crawl_samples = number(arg, value)?,
            "--fixed-point-passes" => params.fixed_point_passes = number(arg, value)?,
            "--parallel-worktrees" => params.parallel_worktrees = number(arg, value)?,
            "--aged-distance" => params.aged_distance = number(arg, value)?,
            "--dirty-mib" => params.dirty_mib = number(arg, value)?,
            "--density-live" => params.density_live = number(arg, value)?,
            "--density-burst" => params.density_burst = number(arg, value)?,
            "--edits" => params.edits = number(arg, value)?,
            "--session-rounds" => params.session_rounds = number(arg, value)?,
            "--concurrency" => params.concurrency = numbers(arg, value)?,
            "--crawl-threads" => params.crawl_threads = numbers(arg, value)?,
            "--distances" => params.distances = numbers(arg, value)?,
            "--size-commit" => {
                let (label, commit) = value
                    .split_once('=')
                    .filter(|(label, commit)| !label.is_empty() && !commit.is_empty())
                    .ok_or_else(|| invalid(format!("{arg} takes <label>=<rev>, not {value:?}")))?;
                params.size_commits.push((label.to_owned(), commit.to_owned()));
            }
            "--fresh-commit" => params.fresh_commit = Some(value.clone()),
            "--prewarm-commit" => params.prewarm_commit = Some(value.clone()),
            "--miss-commit" => params.miss_commit = Some(value.clone()),
            "--git" => rig.tools.git = PathBuf::from(value),
            "--rg" => rig.tools.rg = PathBuf::from(value),
            "--find" => rig.tools.find = PathBuf::from(value),
            "--strace" => rig.tools.strace = PathBuf::from(value),
            other => return Err(invalid(format!("unknown option {other}"))),
        }
    }
    rig.source = source.ok_or_else(|| invalid("run needs --source <bare repository>".into()))?;
    rig.control_dir = control_dir.ok_or_else(|| {
        invalid("run needs --control-dir <directory on a local file system>".into())
    })?;
    if workloads.is_empty() {
        return Err(invalid("run needs a workload id, or `all`".into()));
    }
    Ok(RunArgs { rig, workloads, json })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<RunArgs, BenchError> {
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        parse_run(&args, &format!("hr-bench run {line}"))
    }

    #[test]
    fn a_run_names_its_rig_sizes_and_workloads() {
        let run = parse(
            "--source /s.git --control-dir /c --btrfs-dir /b --agent-socket /run/agent.sock \
             --agent-pid 42 --samples 20 --concurrency 1,4 --size-commit small=HEAD~9 \
             --size-commit big=HEAD --indicative --json /out.json --quiet-wait 30 r0 create-warm",
        )
        .unwrap();
        assert_eq!(run.workloads, ["r0", "create-warm"]);
        assert_eq!(run.json, Some(PathBuf::from("/out.json")));
        assert_eq!(run.rig.source, PathBuf::from("/s.git"));
        assert_eq!(run.rig.btrfs_dir, Some(PathBuf::from("/b")));
        assert_eq!(run.rig.agent_pid, Some(42));
        assert_eq!((run.rig.params.samples, run.rig.params.costly_samples), (20, 3));
        assert_eq!(run.rig.params.concurrency, [1, 4]);
        assert_eq!(
            run.rig.params.size_commits,
            [("small".to_owned(), "HEAD~9".to_owned()), ("big".to_owned(), "HEAD".to_owned())]
        );
        assert!(run.rig.indicative && !run.rig.params.drop_caches);
        assert_eq!(run.rig.quiet_wait, Duration::from_secs(30));
        assert!(run.rig.command.starts_with("hr-bench run --source /s.git"));
        // The defaults are the sizes the budgets name.
        let plain = parse("--source /s.git --control-dir /c all").unwrap();
        assert_eq!(plain.workloads.len(), ids::ALL.len());
        assert_eq!(plain.rig.params, Params::default());
        assert_eq!(plain.rig.commit, "HEAD");
    }

    #[test]
    fn mistakes_are_refused() {
        for line in [
            "--control-dir /c r0",
            "--source /s.git r0",
            "--source /s.git --control-dir /c",
            "--source /s.git --control-dir /c no-such-workload",
            "--source /s.git --control-dir /c --samples many r0",
            "--source /s.git --control-dir /c --concurrency 1,0 r0",
            "--source /s.git --control-dir /c --size-commit HEAD r0",
            "--source /s.git --control-dir /c --frobnicate 1 r0",
            "--source /s.git --control-dir /c r0 --json",
        ] {
            assert!(matches!(parse(line), Err(BenchError::Invalid(_))), "{line}");
        }
    }
}
