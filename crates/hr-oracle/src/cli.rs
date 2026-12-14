//! Argument parsing and command dispatch.
//!
//! Hand written: four subcommands and a dozen flags do not justify a
//! dependency tree.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};

use hr_oracle::fixture::{FixtureConfig, generate};
use hr_oracle::generator::Profile;
use hr_oracle::provider::{CommandSpec, SubjectSpec};
use hr_oracle::replay::ReplayFile;
use hr_oracle::report::{Session, Summary, run_session, shrink_to_file};
use hr_oracle::runner::{ContentPolicy, IndexStat, Plan, Progress, RunConfig, run_with_progress};
use hr_oracle::tmp::TempDir;

pub(crate) const EXIT_OK: u8 = 0;
pub(crate) const EXIT_DIVERGENCE: u8 = 1;
pub(crate) const EXIT_USAGE: u8 = 2;

const USAGE: &str = "\
hr-oracle: twin-worktree differential oracle for hyperrepo

USAGE
  hr-oracle run --source <repo> [--commit <rev>] [--seed N] [--steps K]
                [--subject plain|command:<file.toml>|command|faulty:<name>]
                [--ops-profile files|git|all] [--observe-every N]
                [--content full|cold] [--index-stat every|initial|never]
                [--no-settle] [--workdir D] [--report-dir D] [--exclude-root P]...
                [--ignore-ref-prefix P]... [--shrink-runs N] [--record FILE]
                [--keep-twins] [--progress N] [--stats] [--trace2] [--json]
                [--git PROGRAM]
                [--subject-create CMD --subject-remove CMD [--subject-settle CMD]
                 [--subject-env KEY=VALUE]... [--subject-event NAME=CMD]...]
  hr-oracle replay <file> [--source R] [--commit C] [--subject S] [--workdir D]
                [--observe-every N] [--content P] [--index-stat W] [--no-settle]
                [--exclude-root P]... [--ignore-ref-prefix P]... [--keep-twins]
                [--progress N] [--stats] [--trace2] [--json] [--git PROGRAM]
  hr-oracle shrink <file> [--out FILE] [--shrink-runs N] [replay options]
  hr-oracle fixture <dir> [--seed N] [--files F] [--commits C] [--json]

EXIT CODES
  0  no divergence
  1  divergence found (replay and shrunk replay files are written)
  2  usage or environment error

Run `hr-oracle run` with `--subject command` and the --subject-* flags to
give the provider commands inline instead of in a TOML file. The git program
is `git` from PATH unless --git or the environment variable HR_ORACLE_GIT
names another. See README.md in crates/hr-oracle for the provider contract
and for what is compared.
";

/// Flags that take a value, per command. Anything else is a usage error, so
/// that a typo cannot silently fall back to a default.
const VALUE_FLAGS: &[&str] = &[
    "source",
    "commit",
    "seed",
    "steps",
    "subject",
    "ops-profile",
    "observe-every",
    "workdir",
    "report-dir",
    "exclude-root",
    "shrink-runs",
    "subject-create",
    "subject-remove",
    "subject-settle",
    "subject-env",
    "subject-event",
    "record",
    "out",
    "files",
    "commits",
    "content",
    "index-stat",
    "ignore-ref-prefix",
    "progress",
    "git",
];
const SWITCHES: &[&str] = &["json", "trace2", "help", "no-settle", "keep-twins", "stats"];

#[derive(Debug, Default)]
struct Args {
    positional: Vec<String>,
    values: BTreeMap<String, Vec<String>>,
    switches: Vec<String>,
}

impl Args {
    fn parse(raw: &[String]) -> Result<Self> {
        let mut args = Self::default();
        let mut iter = raw.iter();
        while let Some(arg) = iter.next() {
            let Some(flag) = arg.strip_prefix("--") else {
                args.positional.push(arg.clone());
                continue;
            };
            let (name, inline) = match flag.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (flag, None),
            };
            if SWITCHES.contains(&name) {
                if inline.is_some() {
                    bail!("--{name} takes no value");
                }
                args.switches.push(name.to_owned());
            } else if VALUE_FLAGS.contains(&name) {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        iter.next().cloned().ok_or_else(|| anyhow!("--{name} needs a value"))?
                    }
                };
                args.values.entry(name.to_owned()).or_default().push(value);
            } else {
                bail!("unknown option --{name}");
            }
        }
        Ok(args)
    }

    fn switch(&self, name: &str) -> bool {
        self.switches.iter().any(|s| s == name)
    }

    fn value(&self, name: &str) -> Result<Option<&str>> {
        match self.values.get(name).map(Vec::as_slice) {
            None => Ok(None),
            Some([one]) => Ok(Some(one)),
            Some(_) => bail!("--{name} given more than once"),
        }
    }

    fn all(&self, name: &str) -> Vec<String> {
        self.values.get(name).cloned().unwrap_or_default()
    }

    fn number<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T> {
        match self.value(name)? {
            None => Ok(default),
            Some(text) => {
                text.parse().map_err(|_| anyhow!("--{name}: {text:?} is not a valid number"))
            }
        }
    }

    /// Reject flags that mean nothing to the command at hand.
    fn allow(&self, allowed: &[&str]) -> Result<()> {
        for name in self.values.keys().chain(&self.switches) {
            if !allowed.contains(&name.as_str()) {
                bail!("--{name} is not an option of this command");
            }
        }
        Ok(())
    }
}

/// Which revision of the source the twins start at when none is given: the
/// branch the source has checked out, or its HEAD commit when detached.
fn default_commit(source: &Path) -> Result<String> {
    let scratch = TempDir::new("hr-oracle-probe")?;
    let source = &std::fs::canonicalize(source)
        .with_context(|| format!("source repository {}", source.display()))?;
    let ceiling = source.parent().unwrap_or(source);
    let env = hr_oracle::gitenv::GitEnv::prepare(scratch.path(), ceiling)?;
    let branch = env.git(source, 0, &["symbolic-ref", "--short", "-q", "HEAD"], &[])?;
    if branch.ok() {
        return Ok(branch.stdout_text());
    }
    let head = env
        .git_ok(source, 0, &["rev-parse", "--verify", "HEAD"])
        .with_context(|| format!("{} has no commit to start from", source.display()))?;
    Ok(head.stdout_text())
}

/// `KEY=VALUE` pairs of a repeatable flag.
fn pairs(args: &Args, flag: &str) -> Result<BTreeMap<String, String>> {
    args.all(flag)
        .iter()
        .map(|pair| {
            pair.split_once('=')
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .ok_or_else(|| anyhow!("--{flag} {pair:?} is not KEY=VALUE"))
        })
        .collect()
}

const INLINE_SUBJECT_FLAGS: [&str; 5] =
    ["subject-create", "subject-remove", "subject-settle", "subject-env", "subject-event"];

fn subject_from(args: &Args) -> Result<Option<SubjectSpec>> {
    let inline = INLINE_SUBJECT_FLAGS.iter().any(|f| args.values.contains_key(*f));
    match args.value("subject")? {
        Some("command") => {
            let create = args.value("subject-create")?;
            let remove = args.value("subject-remove")?;
            let (Some(create), Some(remove)) = (create, remove) else {
                bail!("--subject command needs --subject-create and --subject-remove");
            };
            Ok(Some(SubjectSpec::Command(CommandSpec {
                create: create.to_owned(),
                remove: remove.to_owned(),
                settle: args.value("subject-settle")?.map(str::to_owned),
                env: pairs(args, "subject-env")?,
                events: pairs(args, "subject-event")?,
            })))
        }
        _ if inline => {
            bail!("the --subject-* command flags need --subject command")
        }
        Some(text) => Ok(Some(SubjectSpec::parse(text)?)),
        None => Ok(None),
    }
}

/// The work directory of a command: the one the user named, or a temporary
/// one that is removed unless a report was written into it.
enum Workdir {
    Given(PathBuf),
    Temp(TempDir),
}

impl Workdir {
    fn from(args: &Args) -> Result<Self> {
        match args.value("workdir")? {
            Some(dir) => {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("create work directory {dir}"))?;
                Ok(Self::Given(PathBuf::from(dir)))
            }
            None => Ok(Self::Temp(TempDir::new("hr-oracle")?)),
        }
    }

    fn path(&self) -> &Path {
        match self {
            Self::Given(path) => path,
            Self::Temp(temp) => temp.path(),
        }
    }

    fn keep(&mut self) {
        if let Self::Temp(temp) = self {
            temp.keep();
        }
    }

    /// Pass `outcome` through. If it is an error and a twin is still in the
    /// work directory, the provider could not take its worktree down, and
    /// something of it may still be attached there. A temporary work
    /// directory is then kept instead of removed, so that nothing is
    /// deleted through it.
    fn guard<T>(&mut self, outcome: hr_oracle::Result<T>) -> Result<T> {
        if outcome.is_err() {
            let left: Vec<PathBuf> = ["reference", "subject"]
                .iter()
                .map(|twin| self.path().join(twin))
                .filter(|dir| dir.exists())
                .collect();
            if !left.is_empty() {
                self.keep();
                for dir in left {
                    eprintln!("hr-oracle: {} was not removed", dir.display());
                }
            }
        }
        Ok(outcome?)
    }
}

fn print_summary(summary: &Summary, args: &Args) -> Result<ExitCode> {
    if args.switch("json") {
        println!("{}", serde_json::to_string_pretty(summary).context("serialize summary")?);
    } else {
        print!("{}", summary.render());
        if args.switch("stats") {
            print!("{}", summary.coverage.render());
        }
    }
    Ok(ExitCode::from(if summary.diverged() { EXIT_DIVERGENCE } else { EXIT_OK }))
}

/// Progress goes to stderr so that stdout stays one parseable document.
/// Steps are reported every `every` steps (0: never), shrink runs unless
/// the output is JSON.
fn progress_printer(args: &Args) -> Result<impl FnMut(Progress) + use<>> {
    let every: u64 = args.number("progress", 0)?;
    let json = args.switch("json");
    Ok(move |progress| match progress {
        Progress::Step { step, total } => {
            if every > 0 && (step % every == 0 || step == total) {
                eprintln!("step {step} of {total}");
            }
        }
        Progress::Shrink { run, operations } => {
            if !json && (run == 1 || run % 10 == 0) {
                eprintln!("shrinking: run {run}, trying {operations} operations");
            }
        }
    })
}

/// The options every command that makes twins shares.
fn apply_run_options(args: &Args, cfg: &mut RunConfig) -> Result<()> {
    cfg.observe_every = args.number("observe-every", cfg.observe_every)?;
    if let Some(name) = args.value("content")? {
        cfg.content = ContentPolicy::parse(name)
            .ok_or_else(|| anyhow!("--content: {name:?} is not full or cold"))?;
    }
    if let Some(name) = args.value("index-stat")? {
        cfg.index_stat = IndexStat::parse(name)
            .ok_or_else(|| anyhow!("--index-stat: {name:?} is not every, initial or never"))?;
    }
    if args.switch("no-settle") {
        cfg.settle = false;
    }
    if args.values.contains_key("exclude-root") {
        cfg.excluded_roots = args.all("exclude-root");
    }
    if args.values.contains_key("ignore-ref-prefix") {
        cfg.ignored_ref_prefixes = args.all("ignore-ref-prefix");
    }
    cfg.trace2 = args.switch("trace2");
    cfg.keep_twins = args.switch("keep-twins");
    // The one place the environment is consulted: the library takes the
    // program as a parameter.
    cfg.git = match args.value("git")? {
        Some(git) => Some(PathBuf::from(git)),
        None => std::env::var_os("HR_ORACLE_GIT").map(PathBuf::from),
    };
    Ok(())
}

const RUN_FLAGS: &[&str] = &[
    "source",
    "commit",
    "seed",
    "steps",
    "subject",
    "ops-profile",
    "observe-every",
    "workdir",
    "report-dir",
    "exclude-root",
    "shrink-runs",
    "subject-create",
    "subject-remove",
    "subject-settle",
    "subject-env",
    "subject-event",
    "record",
    "content",
    "index-stat",
    "no-settle",
    "ignore-ref-prefix",
    "keep-twins",
    "progress",
    "stats",
    "git",
    "trace2",
    "json",
];

fn cmd_run(args: &Args) -> Result<ExitCode> {
    args.allow(RUN_FLAGS)?;
    if !args.positional.is_empty() {
        bail!("run takes no positional arguments");
    }
    let source =
        PathBuf::from(args.value("source")?.ok_or_else(|| anyhow!("run needs --source <repo>"))?);
    // Absolute, so that a replay file written by this run works from any
    // directory.
    let source = std::fs::canonicalize(&source)
        .with_context(|| format!("source repository {}", source.display()))?;
    let commit = match args.value("commit")? {
        Some(commit) => commit.to_owned(),
        None => default_commit(&source)?,
    };
    let seed: u64 = args.number("seed", 0)?;
    let steps: u64 = args.number("steps", 200)?;
    let profile: Profile =
        args.value("ops-profile")?.unwrap_or("all").parse().map_err(|e: String| anyhow!(e))?;
    let mut workdir = Workdir::from(args)?;
    let report_dir =
        args.value("report-dir")?.map_or_else(|| workdir.path().to_path_buf(), PathBuf::from);
    let mut cfg = RunConfig::new(
        source,
        commit,
        subject_from(args)?.unwrap_or(SubjectSpec::Plain),
        workdir.path().to_path_buf(),
    );
    apply_run_options(args, &mut cfg)?;
    let session = Session {
        cfg,
        report_dir,
        name: format!("seed-{seed}"),
        shrink_runs: args.number("shrink-runs", 200)?,
        record: args.value("record")?.map(PathBuf::from),
    };
    let summary = workdir.guard(run_session(
        &session,
        Plan::Generate { seed, steps, profile },
        &mut progress_printer(args)?,
    ))?;
    let reports_inside = session.report_dir.starts_with(workdir.path());
    if summary.diverged() && (reports_inside || summary.kept_twins.is_some()) {
        // The replay files, or the kept twins, live in the work directory.
        workdir.keep();
    }
    print_summary(&summary, args)
}

const REPLAY_FLAGS: &[&str] = &[
    "source",
    "commit",
    "subject",
    "observe-every",
    "workdir",
    "exclude-root",
    "subject-create",
    "subject-remove",
    "subject-settle",
    "subject-env",
    "subject-event",
    "content",
    "index-stat",
    "no-settle",
    "ignore-ref-prefix",
    "keep-twins",
    "progress",
    "stats",
    "git",
    "trace2",
    "json",
];

/// Load a replay file and build the run configuration, with command line
/// overrides for everything that may have moved since it was recorded.
fn replay_config(args: &Args, workdir: &Path) -> Result<(ReplayFile, RunConfig)> {
    let [file] = args.positional.as_slice() else {
        bail!("expected exactly one replay file");
    };
    let mut replay = ReplayFile::load(Path::new(file))?;
    if let Some(source) = args.value("source")? {
        replay.source = PathBuf::from(source);
    }
    if let Some(commit) = args.value("commit")? {
        commit.clone_into(&mut replay.commit);
    }
    if let Some(subject) = subject_from(args)? {
        replay.subject = subject;
    }
    let mut cfg = RunConfig::new(
        replay.source.clone(),
        replay.commit.clone(),
        replay.subject.clone(),
        workdir.to_path_buf(),
    );
    cfg.observe_every = replay.observe_every;
    cfg.excluded_roots.clone_from(&replay.excluded_roots);
    cfg.ignored_ref_prefixes.clone_from(&replay.ignored_ref_prefixes);
    cfg.content = replay.content;
    cfg.index_stat = replay.index_stat;
    cfg.settle = replay.settle;
    apply_run_options(args, &mut cfg)?;
    Ok((replay, cfg))
}

fn cmd_replay(args: &Args) -> Result<ExitCode> {
    args.allow(REPLAY_FLAGS)?;
    let mut workdir = Workdir::from(args)?;
    let (replay, cfg) = replay_config(args, workdir.path())?;
    let result = workdir.guard(run_with_progress(
        &cfg,
        Plan::Replay(&replay.ops),
        &mut progress_printer(args)?,
    ))?;
    let summary = Summary::from_result(&cfg, &result, replay.seed, None);
    if summary.kept_twins.is_some() {
        workdir.keep();
    }
    print_summary(&summary, args)
}

fn cmd_shrink(args: &Args) -> Result<ExitCode> {
    let mut allowed = REPLAY_FLAGS.to_vec();
    allowed.extend(["out", "shrink-runs"]);
    args.allow(&allowed)?;
    let mut workdir = Workdir::from(args)?;
    let (replay, cfg) = replay_config(args, workdir.path())?;
    let input = PathBuf::from(&args.positional[0]);
    let out = match args.value("out")? {
        Some(out) => PathBuf::from(out),
        None => {
            let name =
                input.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let stem = name
                .strip_suffix(".replay.json")
                .or_else(|| name.strip_suffix(".json"))
                .unwrap_or(&name);
            input.with_file_name(format!("{stem}.shrunk.json"))
        }
    };
    let shrunk = workdir.guard(shrink_to_file(
        &cfg,
        &replay.ops,
        args.number("shrink-runs", 200)?,
        &out,
        &replay,
        &mut progress_printer(args)?,
    ))?;
    let summary = Summary::for_shrink(&cfg, &replay, input, shrunk.map(|s| (s, out)));
    if !args.switch("json") && summary.shrunk.is_none() {
        println!("OK: the recorded operations no longer diverge; nothing to shrink");
        return Ok(ExitCode::from(EXIT_OK));
    }
    print_summary(&summary, args)
}

fn cmd_fixture(args: &Args) -> Result<ExitCode> {
    args.allow(&["seed", "files", "commits", "json"])?;
    let [dir] = args.positional.as_slice() else {
        bail!("fixture needs exactly one target directory");
    };
    let cfg = FixtureConfig {
        seed: args.number("seed", 0)?,
        files: args.number("files", 200)?,
        commits: args.number("commits", 20)?,
    };
    let info = generate(Path::new(dir), &cfg)?;
    if args.switch("json") {
        println!("{}", serde_json::to_string_pretty(&info).context("serialize fixture info")?);
    } else {
        println!(
            "fixture at {dir}: main at {}, {} tracked paths, branches: {}, tags: {}",
            info.head,
            info.tracked_paths,
            info.branches.join(" "),
            info.tags.join(" ")
        );
    }
    Ok(ExitCode::from(EXIT_OK))
}

pub(crate) fn dispatch(raw: &[String]) -> Result<ExitCode> {
    let Some((command, rest)) = raw.split_first() else {
        eprint!("{USAGE}");
        return Ok(ExitCode::from(EXIT_USAGE));
    };
    if matches!(command.as_str(), "help" | "--help" | "-h") {
        print!("{USAGE}");
        return Ok(ExitCode::from(EXIT_OK));
    }
    let args = Args::parse(rest)?;
    if args.switch("help") {
        print!("{USAGE}");
        return Ok(ExitCode::from(EXIT_OK));
    }
    match command.as_str() {
        "run" => cmd_run(&args),
        "replay" => cmd_replay(&args),
        "shrink" => cmd_shrink(&args),
        "fixture" => cmd_fixture(&args),
        other => bail!("unknown command {other:?}; try `hr-oracle help`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args> {
        Args::parse(&args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn flags_values_and_positionals() {
        let a = parse(&[
            "file.json",
            "--seed",
            "7",
            "--steps=30",
            "--json",
            "--exclude-root",
            "a",
            "--exclude-root=b",
        ])
        .unwrap();
        assert_eq!(a.positional, vec!["file.json"]);
        assert_eq!(a.number::<u64>("seed", 0).unwrap(), 7);
        assert_eq!(a.number::<u64>("steps", 0).unwrap(), 30);
        assert_eq!(a.number::<u64>("observe-every", 1).unwrap(), 1);
        assert!(a.switch("json") && !a.switch("trace2"));
        assert_eq!(a.all("exclude-root"), vec!["a", "b"]);
    }

    #[test]
    fn mistakes_are_errors_not_defaults() {
        assert!(parse(&["--sed", "7"]).is_err());
        assert!(parse(&["--seed"]).is_err());
        assert!(parse(&["--json=yes"]).is_err());
        let twice = parse(&["--seed", "1", "--seed", "2"]).unwrap();
        assert!(twice.value("seed").is_err());
        let bad = parse(&["--seed", "x"]).unwrap();
        assert!(bad.number::<u64>("seed", 0).is_err());
        let wrong_command = parse(&["--files", "3"]).unwrap();
        assert!(wrong_command.allow(RUN_FLAGS).is_err());
    }

    #[test]
    fn run_options_override_the_defaults() {
        let args = parse(&[
            "--observe-every=5",
            "--content",
            "cold",
            "--index-stat=initial",
            "--no-settle",
            "--exclude-root",
            ".hr",
            "--ignore-ref-prefix",
            "refs/hr/",
            "--keep-twins",
            "--git",
            "/opt/git/bin/git",
        ])
        .unwrap();
        let mut cfg = RunConfig::new("s".into(), "c".into(), SubjectSpec::Plain, "w".into());
        apply_run_options(&args, &mut cfg).unwrap();
        assert_eq!(cfg.observe_every, 5);
        assert_eq!(cfg.content, ContentPolicy::Cold);
        assert_eq!(cfg.index_stat, IndexStat::Initial);
        assert!(!cfg.settle && cfg.keep_twins && !cfg.trace2);
        assert_eq!(cfg.excluded_roots, vec![".hr"]);
        assert_eq!(cfg.ignored_ref_prefixes, vec!["refs/hr/"]);
        assert_eq!(cfg.git.as_deref(), Some(Path::new("/opt/git/bin/git")));

        let bad = parse(&["--content", "lukewarm"]).unwrap();
        assert!(apply_run_options(&bad, &mut cfg).is_err());
    }

    #[test]
    fn inline_subject_needs_both_commands() {
        let a = parse(&["--subject", "command", "--subject-create", "x"]).unwrap();
        assert!(subject_from(&a).is_err());
        let b = parse(&["--subject-create", "x", "--subject-remove", "y"]).unwrap();
        assert!(subject_from(&b).is_err());
        let c = parse(&[
            "--subject",
            "command",
            "--subject-create",
            "x",
            "--subject-remove",
            "y",
            "--subject-event",
            "remount=umount w; mount w",
            "--subject-env=A=b=c",
        ])
        .unwrap();
        let Some(SubjectSpec::Command(spec)) = subject_from(&c).unwrap() else {
            panic!("a command subject");
        };
        assert_eq!(spec.events["remount"], "umount w; mount w");
        assert_eq!(spec.env["A"], "b=c");
        let d = parse(&[
            "--subject",
            "command",
            "--subject-create",
            "x",
            "--subject-remove",
            "y",
            "--subject-env",
            "novalue",
        ])
        .unwrap();
        assert!(subject_from(&d).is_err());
        assert_eq!(subject_from(&parse(&[]).unwrap()).unwrap(), None);
    }
}
