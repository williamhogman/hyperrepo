//! hr-cli: the `hr` command.
//!
//! ```text
//! hr [--config <file>] [--json] <command>
//!
//!   create --base <ref|commit> [--branch <b>] [--link <path>] [<name>]
//!   remove [--force] <worktree>
//!   fork [--branch <b>] [--link <path>] <worktree> [<name>]
//!   attach [<worktree>]
//!   detach
//!   list
//!   status [<worktree>]
//!   prefetch <ref|commit> [--blobs] [--prewarm] [--template]
//!   doctor
//!   stats
//!   hello
//!   shutdown
//!   eject <worktree> <dest>
//!   salvage <worktree id> <dest>
//!   holder-args
//!   help
//! ```
//!
//! `hr help`, `hr --help`, `hr -h` and `--help` after any command print
//! that list ([`USAGE`]) on standard output and exit 0, with no agent and
//! no configuration.
//!
//! A `<worktree>` is an id (26 characters), a path (anything with a
//! `/`, or `.`), or a name.
//!
//! Exit codes: 0 success; 1 the command ran and the answer is no
//! (`status` on a dirty worktree or one whose status cannot be trusted,
//! `doctor` with a failure, `attach` with a refusal, `detach` with a
//! worktree that stayed mounted); otherwise
//! `hr_common::ErrorKind::exit_code`. Errors go to stderr as
//! `hr: <code> (<kind>): <message>`; with `--json`, as one JSON object on
//! stdout.
//!
//! Text output is for people and for the simplest scripts: `hr create`
//! and `hr fork` print the new worktree's path and nothing else, so that
//! `cd "$(hr create --base main)"` works. Everything else a reply holds
//! (ids, step timings, counters) is in `--json`, which is the contract.
//! That path is the worktree only where it is mounted. In the rootless
//! tier that is inside the namespace the agent runs in, so the agent
//! refuses `create` and `fork` for a caller outside it
//! (`agent.caller_outside`, `unsupported`), and for a caller inside it
//! whose private copy of the mount table the new worktree's mount does
//! not reach (`worktree.unseen`, `unsupported`): `hr` then prints no
//! path.
//!
//! `hr status` wraps stock `git status --porcelain=v2` and is truthful
//! where stock git is not: it exits non-zero when git wrote anything to
//! stderr, when the agent reports the worktree's session unhealthy and
//! when the agent does not answer (architecture, section 5.7;
//! INV-FAIL-CLOSED). It prints git's output unchanged. It runs git as a
//! user's own `git status` runs, optional locks included, so that the
//! token in the index moves on with each status. Harnesses use it, not
//! `git status`.
//!
//! Three commands need no agent and run in the caller's own process, as
//! the caller: `status` (stock git; the agent is asked only for the
//! session's health, and its absence is "unhealthy"), `eject` (stock git
//! makes a plain checkout of a mounted worktree) and `salvage` (copies
//! upper files out with nothing running). `holder-args` prints the
//! command line of `hr-holder` for the configuration, for service units.
//!
//! `shutdown` stops the agent in order: requests in flight end, answered
//! removals are reaped, worktrees stay mounted. A service unit's stop
//! command is `hr shutdown`; the agent handles no signal.
//!
//! There is no plain tier in `hr`: on a node where the probe found no
//! tier, `hr create` fails with `unsupported` (`agent.no_tier`) and says
//! so. A caller that wants a stock worktree runs `git worktree add`.
//!
//! The agent socket is `<run_dir>/agent.sock` of the configuration and
//! nothing else: no environment variable names it.
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, section 7.8.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod init;

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hr_api::control::{
    AgentClient, AttachRequest, CreateRequest, ForkRequest, HealthReply, PrefetchRequest,
    RemoveRequest, Reply, Request, Severity, WorktreeInfo, WorktreeQuery, WorktreeRef,
};
use hr_api::{ClientError, Config};
use hr_common::error::{Classify, ErrorKind};
use hr_common::frame::FrameError;
use hr_common::{ErrorInfo, VolumeLayout, WorktreeId};
use hr_worktree::git::{GitCall, GitRunner};

/// A parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// `--config <file>`.
    pub config: Option<PathBuf>,
    /// `--json`: machine output.
    pub json: bool,
    /// The command.
    pub command: Command,
}

/// What to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A command that is one request to the agent, whose reply is
    /// printed.
    Agent(Request),
    /// `status`: stock git status plus the agent's health.
    Status(Option<WorktreeRef>),
    /// `eject <worktree> <dest>`: no agent.
    Eject(WorktreeRef, PathBuf),
    /// `holder-args`: print `hr_api::Config::holder_args`. No agent.
    HolderArgs,
    /// `salvage <worktree> <dest>`: no agent. Accepts a ULID id (works
    /// even when record metadata is damaged), path, or name.
    Salvage(WorktreeRef, PathBuf),
    /// `init`: generate a local single-node `config.toml`. No agent, no
    /// existing configuration.
    Init(init::InitRequest),
    /// `help`, `--help`, `-h`: print [`USAGE`]. No agent, no
    /// configuration.
    Help,
}

/// Every command the parser knows, in the order of [`USAGE`].
pub const COMMANDS: [&str; 17] = [
    "init",
    "create",
    "remove",
    "fork",
    "attach",
    "detach",
    "list",
    "status",
    "prefetch",
    "doctor",
    "stats",
    "hello",
    "shutdown",
    "eject",
    "salvage",
    "holder-args",
    "help",
];

/// What `hr help` prints: every command with its arguments.
pub const USAGE: &str = "\
usage: hr [--config <file>] [--json] <command>

  init [--repo <path|url>] [--root <dir>] [--run-dir <dir>] [--listen <addr>]
       [--name <repo>] [--ref <ref>] [--rootless] [--force]
                                 generate a local single-node config.toml
  create --base <ref|commit> [--branch <b>] [--link <path>] [<name>]
                                 make a worktree; prints its path
  remove [--force] <worktree>    remove a worktree; refused while it holds work
  fork [--branch <b>] [--link <path>] <worktree> [<name>]
                                 copy a worktree with its changes
  attach [<worktree>]            mount the worktrees of the volume (root)
  detach                         unmount them and sync (root)
  list                           the worktrees of the volume
  status [<worktree>]            git status that fails closed
  prefetch <ref|commit> [--blobs] [--prewarm] [--template]
                                 make a commit present on the node
  doctor                         check the node and every worktree
  stats                          counters of every process
  hello                          versions, tier and whether the server answers
  shutdown                       stop the agent in order (root)
  eject <worktree> <dest>        a plain stock checkout of a worktree
  salvage <worktree> <dest>      copy changed files out with nothing running
  holder-args                    the command line of hr-holder
  help                           this text

A <worktree> is an id, a path (anything with a slash, or .), or a name.
";

/// A command line that cannot be run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CliError {
    /// The arguments do not form a command.
    #[error("{0}\ntry: hr help")]
    Usage(String),
    /// The agent answered a request with a reply of another kind.
    #[error("the agent answered {request} with an unexpected reply")]
    UnexpectedReply {
        /// The request.
        request: &'static str,
    },
    /// Output could not be written.
    #[error("cannot write the output: {0}")]
    Output(String),
}

impl Classify for CliError {
    fn kind(&self) -> ErrorKind {
        match self {
            CliError::Usage(_) => ErrorKind::Invalid,
            CliError::UnexpectedReply { .. } => ErrorKind::Internal,
            CliError::Output(_) => ErrorKind::Unavailable,
        }
    }

    fn code(&self) -> &'static str {
        match self {
            CliError::Usage(_) => "cli.usage",
            CliError::UnexpectedReply { .. } => "cli.unexpected_reply",
            CliError::Output(_) => "cli.output",
        }
    }
}

/// How a `<worktree>` argument names a worktree.
#[must_use]
pub fn worktree_ref(text: &str) -> WorktreeRef {
    if let Ok(id) = text.parse::<WorktreeId>() {
        WorktreeRef::Id(id)
    } else if text.contains('/') || text == "." {
        WorktreeRef::Path(PathBuf::from(text))
    } else {
        WorktreeRef::Name(text.to_owned())
    }
}

/// The options and positional arguments of one command.
struct Rest {
    flags: Vec<String>,
    values: Vec<(String, String)>,
    positional: Vec<String>,
}

impl Rest {
    /// Split the arguments after the command name. `valued` lists the
    /// options that take a value; any other `--x` is a flag.
    fn split(args: &[String], valued: &[&str]) -> Result<Rest, CliError> {
        let mut rest = Rest { flags: Vec::new(), values: Vec::new(), positional: Vec::new() };
        let mut iter = args.iter();
        let mut positional_only = false;
        while let Some(arg) = iter.next() {
            if positional_only {
                rest.positional.push(arg.clone());
            } else if arg == "--" {
                positional_only = true;
            } else if valued.contains(&arg.as_str()) {
                let value =
                    iter.next().ok_or_else(|| CliError::Usage(format!("{arg} needs a value")))?;
                rest.values.push((arg.clone(), value.clone()));
            } else if arg.starts_with("--") {
                rest.flags.push(arg.clone());
            } else {
                rest.positional.push(arg.clone());
            }
        }
        Ok(rest)
    }

    fn value(&self, name: &str) -> Option<String> {
        self.values.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
    }

    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|flag| flag == name)
    }

    /// Fail on a flag the command does not know, or on too many
    /// positional arguments.
    fn check(&self, command: &str, flags: &[&str], max_positional: usize) -> Result<(), CliError> {
        if let Some(unknown) = self.flags.iter().find(|flag| !flags.contains(&flag.as_str())) {
            return Err(CliError::Usage(format!("hr {command}: unknown option {unknown}")));
        }
        if self.positional.len() > max_positional {
            return Err(CliError::Usage(format!("hr {command}: too many arguments")));
        }
        Ok(())
    }

    fn required(&self, command: &str, index: usize, what: &str) -> Result<&str, CliError> {
        self.positional
            .get(index)
            .map(String::as_str)
            .ok_or_else(|| CliError::Usage(format!("hr {command}: missing {what}")))
    }
}

/// Parse the arguments after the program name.
pub fn parse(args: &[String]) -> Result<Invocation, CliError> {
    let mut config = None;
    let mut json = false;
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        match arg.as_str() {
            "--config" => {
                let file = args
                    .get(at + 1)
                    .ok_or_else(|| CliError::Usage("--config needs a file".into()))?;
                config = Some(PathBuf::from(file));
                at += 2;
            }
            "--json" => {
                json = true;
                at += 1;
            }
            _ => break,
        }
    }
    let name = args.get(at).ok_or_else(|| CliError::Usage("no command".into()))?.as_str();
    let args = &args[at + 1..];
    // Asking for help is never a mistake: before or after a command.
    let wants_help = |arg: &String| arg == "--help" || arg == "-h";
    if matches!(name, "help" | "--help" | "-h")
        || (COMMANDS.contains(&name) && args.iter().any(wants_help))
    {
        return Ok(Invocation { config, json, command: Command::Help });
    }
    let command = match name {
        "init" => {
            let rest = Rest::split(
                args,
                &["--repo", "--root", "--run-dir", "--listen", "--name", "--ref"],
            )?;
            rest.check(name, &["--rootless", "--force"], 0)?;
            Command::Init(init::InitRequest {
                repo: rest.value("--repo"),
                root: rest.value("--root").map(PathBuf::from),
                run_dir: rest.value("--run-dir").map(PathBuf::from),
                listen: rest.value("--listen"),
                name: rest.value("--name"),
                git_ref: rest.value("--ref"),
                rootless: rest.flag("--rootless"),
                force: rest.flag("--force"),
            })
        }
        "create" => {
            let rest = Rest::split(args, &["--base", "--branch", "--link"])?;
            rest.check(name, &[], 1)?;
            let base = rest
                .value("--base")
                .ok_or_else(|| CliError::Usage("hr create: --base is required".into()))?;
            Command::Agent(Request::Create(CreateRequest {
                base,
                branch: rest.value("--branch"),
                name: rest.positional.first().cloned(),
                link: rest.value("--link").map(PathBuf::from),
            }))
        }
        "remove" => {
            let rest = Rest::split(args, &[])?;
            rest.check(name, &["--force"], 1)?;
            Command::Agent(Request::Remove(RemoveRequest {
                worktree: worktree_ref(rest.required(name, 0, "a worktree")?),
                force: rest.flag("--force"),
            }))
        }
        "fork" => {
            let rest = Rest::split(args, &["--branch", "--link"])?;
            rest.check(name, &[], 2)?;
            Command::Agent(Request::Fork(ForkRequest {
                source: worktree_ref(rest.required(name, 0, "a worktree")?),
                branch: rest.value("--branch"),
                name: rest.positional.get(1).cloned(),
                link: rest.value("--link").map(PathBuf::from),
            }))
        }
        "attach" => {
            let rest = Rest::split(args, &[])?;
            rest.check(name, &[], 1)?;
            let worktree = rest.positional.first().map(|text| worktree_ref(text));
            Command::Agent(Request::Attach(AttachRequest { worktree }))
        }
        "prefetch" => {
            let rest = Rest::split(args, &[])?;
            rest.check(name, &["--blobs", "--prewarm", "--template"], 1)?;
            Command::Agent(Request::Prefetch(PrefetchRequest {
                base: rest.required(name, 0, "a ref or commit")?.to_owned(),
                blobs: rest.flag("--blobs"),
                prewarm: rest.flag("--prewarm"),
                template: rest.flag("--template"),
            }))
        }
        "status" => {
            let rest = Rest::split(args, &[])?;
            rest.check(name, &[], 1)?;
            Command::Status(rest.positional.first().map(|text| worktree_ref(text)))
        }
        "eject" => {
            let rest = Rest::split(args, &[])?;
            rest.check(name, &[], 2)?;
            Command::Eject(
                worktree_ref(rest.required(name, 0, "a worktree")?),
                PathBuf::from(rest.required(name, 1, "a destination")?),
            )
        }
        "salvage" => {
            let rest = Rest::split(args, &[])?;
            rest.check(name, &[], 2)?;
            Command::Salvage(
                worktree_ref(rest.required(name, 0, "a worktree")?),
                PathBuf::from(rest.required(name, 1, "a destination")?),
            )
        }
        "detach" | "list" | "doctor" | "stats" | "hello" | "shutdown" => {
            Rest::split(args, &[])?.check(name, &[], 0)?;
            Command::Agent(match name {
                "detach" => Request::Detach,
                "list" => Request::List,
                "doctor" => Request::Doctor,
                "hello" => Request::Hello,
                "shutdown" => Request::Shutdown,
                _ => Request::Stats,
            })
        }
        "holder-args" => {
            Rest::split(args, &[])?.check(name, &[], 0)?;
            Command::HolderArgs
        }
        other => return Err(CliError::Usage(format!("unknown command {other:?}"))),
    };
    Ok(Invocation { config, json, command })
}

/// How long `hr` waits for the agent: a create at a commit the node does
/// not hold fetches trees and may wait for an ingest.
pub const AGENT_TIMEOUT: Duration = Duration::from_secs(120);

/// Exit code 1: the command ran and the answer is no.
pub const EXIT_NO: u8 = 1;

/// Where a command writes.
pub struct Output<'a> {
    /// Standard output.
    pub out: &'a mut dyn Write,
    /// Standard error.
    pub err: &'a mut dyn Write,
}

impl std::fmt::Debug for Output<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Output").finish_non_exhaustive()
    }
}

/// An absolute form of a path the caller gave: the agent has no working
/// directory of the caller's.
fn absolute(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) }
}

fn absolute_ref(cwd: &Path, reference: &WorktreeRef) -> WorktreeRef {
    match reference {
        WorktreeRef::Path(path) => {
            // `.` and `./x` name the directory itself, not a child of it.
            let joined = absolute(cwd, path);
            WorktreeRef::Path(joined.components().collect())
        }
        other => other.clone(),
    }
}

/// A request with every path made absolute against the caller's working
/// directory.
#[must_use]
pub fn localized(request: &Request, cwd: &Path) -> Request {
    let link = |link: &Option<PathBuf>| link.as_deref().map(|path| absolute(cwd, path));
    match request {
        Request::Create(create) => {
            Request::Create(CreateRequest { link: link(&create.link), ..create.clone() })
        }
        Request::Fork(fork) => Request::Fork(ForkRequest {
            source: absolute_ref(cwd, &fork.source),
            link: link(&fork.link),
            ..fork.clone()
        }),
        Request::Remove(remove) => Request::Remove(RemoveRequest {
            worktree: absolute_ref(cwd, &remove.worktree),
            force: remove.force,
        }),
        Request::Attach(attach) => Request::Attach(AttachRequest {
            worktree: attach.worktree.as_ref().map(|reference| absolute_ref(cwd, reference)),
        }),
        Request::Health(query) => {
            Request::Health(WorktreeQuery { worktree: absolute_ref(cwd, &query.worktree) })
        }
        other => other.clone(),
    }
}

/// The exit code of a reply: 1 when the answer is "no".
#[must_use]
pub fn reply_exit(reply: &Reply) -> u8 {
    let no = match reply {
        Reply::Doctor(report) => {
            report.findings.iter().any(|finding| finding.severity == Severity::Failure)
        }
        Reply::Attached(attached) => !attached.refused.is_empty(),
        // A worktree that stayed mounted: the volume is not detached.
        Reply::Detached { busy, .. } => !busy.is_empty(),
        _ => false,
    };
    if no { EXIT_NO } else { 0 }
}

/// A duration in the unit that reads best.
fn duration(ns: u64) -> String {
    // Precision loss above 2^53 ns is 104 days: no step takes that long.
    #[allow(clippy::cast_precision_loss)]
    let ns = ns as f64;
    if ns >= 1e9 {
        format!("{:.2} s", ns / 1e9)
    } else if ns >= 1e6 {
        format!("{:.2} ms", ns / 1e6)
    } else {
        format!("{:.0} us", ns / 1e3)
    }
}

/// The path of a worktree for people, or what it lacks.
fn place(worktree: &WorktreeInfo) -> String {
    worktree
        .path
        .as_ref()
        .map_or_else(|| "(not mounted)".to_owned(), |path| path.display().to_string())
}

/// One line per worktree, in columns.
fn table(worktrees: &[WorktreeInfo]) -> String {
    let rows: Vec<[String; 6]> = worktrees
        .iter()
        .map(|worktree| {
            [
                worktree.name.clone(),
                worktree.state.to_string(),
                worktree.slot.map_or_else(|| "-".to_owned(), |slot| slot.to_string()),
                worktree.base.to_string()[..12].to_owned(),
                worktree.id.to_string(),
                place(worktree),
            ]
        })
        .collect();
    let header = ["NAME", "STATE", "SLOT", "BASE", "ID", "PATH"].map(str::to_owned);
    let mut widths = header.clone().map(|cell| cell.len());
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let mut text = String::new();
    for row in std::iter::once(&header).chain(&rows) {
        let line: Vec<String> =
            row.iter().zip(widths).map(|(cell, width)| format!("{cell:<width$}")).collect();
        let _ = writeln!(text, "{}", line.join("  ").trim_end());
    }
    text
}

/// The text form of a reply: what `hr` prints without `--json`. Ends
/// with a newline.
#[must_use]
pub fn render(reply: &Reply) -> String {
    let mut text = String::new();
    match reply {
        Reply::Hello(hello) => {
            let _ = writeln!(
                text,
                "hyperrepod {}, control api {}",
                hello.agent_version, hello.api_version
            );
            let tier = hello.tier.map_or_else(
                || "none: creates are refused (see hr doctor)".to_owned(),
                |tier| tier.to_string(),
            );
            let _ = writeln!(text, "tier: {tier}");
            let snapfs = match (hello.snapfs_up, hello.session) {
                (true, Some(session)) => format!("up, session {session}"),
                (true, None) => "up".to_owned(),
                (false, _) => "not answering".to_owned(),
            };
            let _ = writeln!(text, "snapfs: {snapfs}");
            let server = if hello.server_up { "up" } else { "not answering" };
            let _ = writeln!(text, "server: {server}");
        }
        // The path and nothing else: `cd "$(hr create --base main)"`.
        Reply::Created(created) => {
            let _ = writeln!(text, "{}", place(&created.worktree));
        }
        Reply::Removed(removed) => {
            let total: u64 = removed.steps.iter().map(|step| step.dur_ns).sum();
            if removed.condemned {
                let _ = writeln!(
                    text,
                    "removed {}: the mount was busy; it is detached, and its files are deleted \
                     when its last user leaves",
                    removed.id
                );
            } else {
                let _ = writeln!(text, "removed {} in {}", removed.id, duration(total));
            }
        }
        Reply::Attached(attached) => {
            for worktree in &attached.attached {
                let _ = writeln!(
                    text,
                    "attached {} ({}) at {}",
                    worktree.name,
                    worktree.id,
                    place(worktree)
                );
            }
            for refusal in &attached.refused {
                let _ =
                    writeln!(text, "refused {}: {}: {}", refusal.id, refusal.code, refusal.message);
            }
            if attached.attached.is_empty() && attached.refused.is_empty() {
                let _ = writeln!(text, "nothing to attach: every live worktree is mounted");
            }
        }
        Reply::Detached { unmounted, busy } => {
            let _ = writeln!(text, "unmounted {unmounted} worktrees");
            for id in busy {
                let _ = writeln!(text, "still mounted: {id} is in use");
            }
            if !busy.is_empty() {
                let _ = writeln!(text, "the volume is not detached");
            }
        }
        Reply::List { worktrees } => text.push_str(&table(worktrees)),
        Reply::Health(health) => {
            let yes_no = |yes: bool| if yes { "yes" } else { "no" };
            let _ = writeln!(text, "{} ({})", health.worktree.name, health.worktree.id);
            let _ = writeln!(text, "mounted: {}", yes_no(health.mounted));
            let _ = writeln!(text, "session current: {}", yes_no(health.session_current));
            let _ = writeln!(text, "snapfs up: {}", yes_no(health.snapfs_up));
        }
        Reply::Prefetched(prefetched) => {
            let _ = write!(
                text,
                "prefetched {}: {} trees, {} blobs, {} network requests",
                prefetched.commit, prefetched.trees, prefetched.blobs, prefetched.net_requests
            );
            if prefetched.prewarmed {
                text.push_str(", pre-warmed");
            }
            if prefetched.template {
                text.push_str(", template baked");
            }
            text.push('\n');
        }
        Reply::Doctor(report) => {
            let tier = report.tier.map_or_else(|| "none".to_owned(), |tier| tier.to_string());
            let _ = writeln!(text, "tier: {tier}");
            let _ = writeln!(text, "kernel: {}", report.kernel);
            for finding in &report.findings {
                let mark = match finding.severity {
                    Severity::Ok => "ok  ",
                    Severity::Warning => "warn",
                    Severity::Failure => "FAIL",
                };
                let _ = writeln!(text, "{mark}  {}  {}", finding.check, finding.message);
            }
        }
        Reply::Stats(stats) => {
            for process in &stats.processes {
                let state = if process.up { "up" } else { "not answering" };
                let _ = writeln!(text, "{}: {state}", process.process);
                // Zeros are in `--json`; here they would bury the rest.
                for (name, value) in process.counters.iter().filter(|(_, value)| **value != 0) {
                    let _ = writeln!(text, "  {name} {value}");
                }
            }
            let _ = writeln!(text, "gauges:");
            for (name, value) in &stats.gauges {
                let _ = writeln!(text, "  {name} {value}");
            }
        }
        Reply::Done => text.push_str("done\n"),
    }
    text
}

/// What `hr status` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    /// The directory git ran in, when it ran.
    pub dir: Option<PathBuf>,
    /// git's standard output, unchanged: porcelain v2.
    pub stdout: Vec<u8>,
    /// git's standard error, unchanged.
    pub stderr: Vec<u8>,
    /// git's exit code, `None` when it did not run or was killed.
    pub git_code: Option<i32>,
    /// What the agent said about the worktree's session, when it
    /// answered.
    pub health: Option<HealthReply>,
    /// Why the output cannot be trusted. Empty when it can.
    pub doubts: Vec<String>,
}

impl StatusReport {
    /// Whether git's answer is the truth about the tree: git ran to the
    /// end, wrote nothing to stderr, and the agent vouches for the
    /// session.
    #[must_use]
    pub fn trusted(&self) -> bool {
        self.doubts.is_empty()
    }

    /// Whether the worktree is clean, as far as a trusted status says.
    #[must_use]
    pub fn clean(&self) -> bool {
        self.trusted() && self.stdout.is_empty()
    }

    /// The exit code: 0 clean, 1 dirty or not to be trusted.
    #[must_use]
    pub fn exit(&self) -> u8 {
        if self.clean() { 0 } else { EXIT_NO }
    }

    /// The `--json` form.
    #[must_use]
    pub fn json(&self) -> serde_json::Value {
        let entries: Vec<String> =
            String::from_utf8_lossy(&self.stdout).lines().map(str::to_owned).collect();
        serde_json::json!({
            "status": {
                "clean": self.clean(),
                "dirty": !self.clean(),
                "trusted": self.trusted(),
                "doubts": self.doubts,
                "dir": self.dir,
                "entries": entries,
                "stderr": String::from_utf8_lossy(&self.stderr),
                "git_code": self.git_code,
                "health": self.health,
            }
        })
    }
}

/// The arguments of the status `hr status` wraps.
pub const STATUS_ARGS: [&str; 2] = ["status", "--porcelain=v2"];

/// Run stock `git status --porcelain=v2` in `dir` and judge its answer
/// with what the agent said about the session.
///
/// `health` is the agent's answer to `Health` for the worktree, or why
/// there is none. An agent that does not answer is a doubt, never a
/// pass (INV-FAIL-CLOSED). git runs when `dir` is known, also when the
/// agent is down: the caller still sees what git says.
pub fn status(
    git: &dyn GitRunner,
    dir: Option<&Path>,
    health: Result<HealthReply, ErrorInfo>,
) -> StatusReport {
    let mut report = StatusReport {
        dir: dir.map(Path::to_path_buf),
        stdout: Vec::new(),
        stderr: Vec::new(),
        git_code: None,
        health: None,
        doubts: Vec::new(),
    };
    match health {
        Ok(health) => {
            if !health.mounted {
                report.doubts.push(format!(
                    "worktree {} is {} and not mounted",
                    health.worktree.id, health.worktree.state
                ));
            } else if !health.session_current {
                report.doubts.push(
                    "the overlay is bound to a snapshot session that is gone; stop its users, \
                     unmount it and run hr attach"
                        .to_owned(),
                );
            }
            report.health = Some(health);
        }
        Err(error) => {
            report.doubts.push(format!("the agent did not vouch for the session: {error}"));
        }
    }
    let Some(dir) = dir else {
        report.doubts.push("the worktree's directory is not known".to_owned());
        return report;
    };
    // As a user's own status runs: with the hook, and with the optional
    // lock, so that git stores the new token.
    let env = [("GIT_OPTIONAL_LOCKS", OsString::from("1"))];
    match git.run(&GitCall { cwd: dir, args: &STATUS_ARGS, env: &env, run_as: None }) {
        Ok(output) => {
            if output.code != Some(0) {
                report.doubts.push(match output.code {
                    Some(code) => format!("git status exited with {code}"),
                    None => "git status was killed".to_owned(),
                });
            }
            if !output.stderr.is_empty() {
                // Stock git reports a path it could not stat here and
                // exits 0 (architecture, section 5.7).
                report.doubts.push("git status wrote to stderr".to_owned());
            }
            report.git_code = output.code;
            report.stdout = output.stdout;
            report.stderr = output.stderr;
        }
        Err(error) => report.doubts.push(format!("git status did not run: {error}")),
    }
    report
}

/// The wire form of a failed call: the agent's own kind, code and
/// message when it answered with an error, the transport's otherwise.
fn call_error(error: &ClientError) -> ErrorInfo {
    match error {
        ClientError::Frame(FrameError::Remote(info)) => info.clone(),
        other => ErrorInfo::of(other),
    }
}

/// Print an error and return its exit code.
fn fail(json: bool, io: &mut Output<'_>, info: &ErrorInfo) -> u8 {
    // An error that cannot be printed has nowhere else to go.
    if json {
        let object = serde_json::json!({
            "error": { "kind": info.kind.name(), "code": info.code, "message": info.message }
        });
        let _ = writeln!(io.out, "{object}");
    } else {
        let _ = writeln!(io.err, "hr: {info}");
    }
    info.kind.exit_code()
}

/// Print an error of this workspace and return its exit code.
pub fn fail_with<E: Classify + std::fmt::Display>(
    json: bool,
    io: &mut Output<'_>,
    error: &E,
) -> u8 {
    fail(json, io, &ErrorInfo::of(error))
}

/// Write to standard output; a closed pipe is an error of the command.
fn print(json: bool, io: &mut Output<'_>, text: &[u8], exit: u8) -> u8 {
    match io.out.write_all(text).and_then(|()| io.out.flush()) {
        Ok(()) => exit,
        Err(error) => fail_with(json, io, &CliError::Output(error.to_string())),
    }
}

/// One request to the agent of a configuration.
fn call(config: &Config, request: &Request) -> Result<Reply, ClientError> {
    let socket = config.run_layout().agent_socket();
    AgentClient::connect(&socket, Some(AGENT_TIMEOUT))?.call(request)
}

/// Run a parsed command line and return its exit code.
///
/// `git` is stock git for the commands that run it in the caller's
/// process (`status`, `eject`); `cwd` is the caller's working
/// directory, against which relative paths are read.
pub fn execute(
    invocation: &Invocation,
    config: &Config,
    git: &dyn GitRunner,
    cwd: &Path,
    io: &mut Output<'_>,
) -> u8 {
    let json = invocation.json;
    match &invocation.command {
        Command::Help => print(json, io, USAGE.as_bytes(), 0),
        Command::Agent(request) => match call(config, &localized(request, cwd)) {
            Ok(reply) => {
                let text = if json {
                    match serde_json::to_string_pretty(&reply) {
                        Ok(text) => text + "\n",
                        Err(error) => {
                            return fail_with(json, io, &CliError::Output(error.to_string()));
                        }
                    }
                } else {
                    render(&reply)
                };
                print(json, io, text.as_bytes(), reply_exit(&reply))
            }
            Err(error) => fail(json, io, &call_error(&error)),
        },
        Command::Status(reference) => {
            let reference = absolute_ref(
                cwd,
                &reference.clone().unwrap_or_else(|| WorktreeRef::Path(cwd.to_path_buf())),
            );
            let query = Request::Health(WorktreeQuery { worktree: reference.clone() });
            let health = match call(config, &query) {
                Ok(Reply::Health(health)) => Ok(health),
                Ok(_) => Err(ErrorInfo::of(&CliError::UnexpectedReply { request: "health" })),
                Err(error) => Err(call_error(&error)),
            };
            // Where git runs: the worktree's root as the agent names it;
            // without an agent, the path the caller named, or the slot of
            // the record on the volume.
            let dir = match (&health, &reference) {
                (Ok(health), _) => health.worktree.path.clone(),
                (Err(_), WorktreeRef::Path(path)) => Some(path.clone()),
                (Err(_), named) => {
                    let volume = VolumeLayout::of_volume(&config.volume.path);
                    hr_worktree::lifecycle::find_record(&volume, &config.node.slot_root, named)
                        .ok()
                        .and_then(|record| record.slot)
                        .map(|slot| slot.path(&config.node.slot_root))
                }
            };
            // An agent that answered "no such worktree" is an answer, not
            // a doubt: there is nothing to run git in.
            if let (Err(error), None) = (&health, &dir) {
                return fail(json, io, error);
            }
            let agent_failed = health.as_ref().err().cloned();
            let report = status(git, dir.as_deref(), health);
            if json {
                let text = report.json().to_string() + "\n";
                let exit = agent_failed.map_or(report.exit(), |error| error.kind.exit_code());
                return print(json, io, text.as_bytes(), exit);
            }
            let _ = io.err.write_all(&report.stderr);
            for doubt in &report.doubts {
                let _ = writeln!(io.err, "hr: this status cannot be trusted: {doubt}");
            }
            let exit = agent_failed.map_or(report.exit(), |error| error.kind.exit_code());
            print(json, io, &report.stdout, exit)
        }
        Command::Eject(worktree, dest) => {
            // No agent: the caller's own process, as the caller.
            let volume = VolumeLayout::of_volume(&config.volume.path);
            let slot_root = &config.node.slot_root;
            let dest = absolute(cwd, dest);
            let ejected = hr_worktree::lifecycle::find_record(
                &volume,
                slot_root,
                &absolute_ref(cwd, worktree),
            )
            .and_then(|record| {
                hr_worktree::lifecycle::eject(&volume, slot_root, git, record.id, &dest)
            });
            match ejected {
                Ok(()) if json => {
                    let text = serde_json::json!({ "ejected": { "dest": dest } }).to_string();
                    print(json, io, (text + "\n").as_bytes(), 0)
                }
                Ok(()) => print(json, io, format!("ejected to {}\n", dest.display()).as_bytes(), 0),
                Err(error) => fail_with(json, io, &error),
            }
        }
        Command::HolderArgs => {
            let args = config.holder_args();
            let text = if json {
                serde_json::json!({ "holder_args": args }).to_string()
            } else {
                args.join(" ")
            };
            print(json, io, (text + "\n").as_bytes(), 0)
        }
        Command::Init(request) => {
            match init::run(request, invocation.config.as_deref(), git, cwd) {
                Ok(report) if json => {
                    let text = report.json().to_string() + "\n";
                    print(json, io, text.as_bytes(), 0)
                }
                Ok(report) => print(json, io, report.render_text().as_bytes(), 0),
                Err(error) => fail_with(json, io, &error),
            }
        }
        Command::Salvage(worktree, dest) => {
            let volume = VolumeLayout::of_volume(&config.volume.path);
            let dest = absolute(cwd, dest);
            let id = match worktree {
                WorktreeRef::Id(id) => Ok(*id),
                other => hr_worktree::lifecycle::find_record(
                    &volume,
                    &config.node.slot_root,
                    &absolute_ref(cwd, other),
                )
                .map(|record| record.id),
            };
            match id
                .and_then(|id| hr_worktree::lifecycle::salvage(&volume, id, &dest).map(|n| (id, n)))
            {
                Ok((id, files)) if json => {
                    let text = serde_json::json!({
                        "salvaged": {
                            "worktree_id": id.to_string(),
                            "files": files,
                            "dest": dest,
                        }
                    })
                    .to_string();
                    print(json, io, (text + "\n").as_bytes(), 0)
                }
                Ok((_id, files)) => {
                    let text = format!("{files} files copied to {}\n", dest.display());
                    print(json, io, text.as_bytes(), 0)
                }
                Err(error) => fail_with(json, io, &error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_line(line: &str) -> Result<Invocation, CliError> {
        parse(&line.split_whitespace().map(String::from).collect::<Vec<_>>())
    }

    #[test]
    fn commands_become_requests() {
        let create =
            parse_line("--json create --base refs/heads/main --branch fix fix-login").unwrap();
        assert!(create.json);
        assert_eq!(
            create.command,
            Command::Agent(Request::Create(CreateRequest {
                base: "refs/heads/main".into(),
                branch: Some("fix".into()),
                name: Some("fix-login".into()),
                link: None,
            }))
        );
        let remove = parse_line("remove --force /hr/wt/s007").unwrap();
        assert_eq!(
            remove.command,
            Command::Agent(Request::Remove(RemoveRequest {
                worktree: WorktreeRef::Path("/hr/wt/s007".into()),
                force: true,
            }))
        );
        assert_eq!(parse_line("list").unwrap().command, Command::Agent(Request::List));
        assert_eq!(parse_line("status").unwrap().command, Command::Status(None));
        assert_eq!(parse_line("hello").unwrap().command, Command::Agent(Request::Hello));
        assert_eq!(parse_line("shutdown").unwrap().command, Command::Agent(Request::Shutdown));
        assert_eq!(parse_line("holder-args").unwrap().command, Command::HolderArgs);
        assert!(matches!(
            parse_line("eject fix-login /tmp/out").unwrap().command,
            Command::Eject(WorktreeRef::Name(_), _)
        ));
        assert!(matches!(
            parse_line("salvage 01ARZ3NDEKTSV4RRFFQ69G5FAV /tmp/out").unwrap().command,
            Command::Salvage(WorktreeRef::Id(_), _)
        ));
        assert!(matches!(
            parse_line("salvage -- worker-1 /tmp/out").unwrap().command,
            Command::Salvage(WorktreeRef::Name(ref n), _) if n == "worker-1"
        ));
        assert!(matches!(
            parse_line("--json init --repo /tmp/demo --rootless --force").unwrap().command,
            Command::Init(ref req) if req.rootless && req.force && req.repo.as_deref() == Some("/tmp/demo")
        ));
    }

    #[test]
    fn help_lists_every_command_the_parser_knows() {
        for line in ["help", "--help", "-h", "--json help", "create --help", "remove -h x"] {
            assert_eq!(parse_line(line).unwrap().command, Command::Help, "{line}");
        }
        // Every name in the list is a command of the parser, and has a
        // line of its own in the text.
        for name in COMMANDS {
            let known = match parse_line(name) {
                Ok(_) => true,
                Err(error) => !error.to_string().contains("unknown command"),
            };
            assert!(known, "{name} is listed and not parsed");
            assert!(
                USAGE.lines().any(|line| line
                    .strip_prefix("  ")
                    .is_some_and(|rest| { rest.split_whitespace().next() == Some(name) })),
                "{name} has no line in the usage text"
            );
        }
        // And every command line of the usage text names a listed command.
        for line in USAGE.lines() {
            let Some(rest) = line.strip_prefix("  ") else { continue };
            if rest.starts_with(' ') {
                continue;
            }
            let name = rest.split_whitespace().next().unwrap();
            assert!(COMMANDS.contains(&name), "{name} is in the usage text and not listed");
        }
        // A mistake points at the help.
        let error = parse_line("frobnicate").unwrap_err().to_string();
        assert!(error.contains("unknown command") && error.ends_with("try: hr help"), "{error}");
        // `hr help` prints the text on standard output and exits 0.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let exit = execute(
            &parse_line("help").unwrap(),
            &Config::default(),
            &ScriptedGit::new(),
            Path::new("/"),
            &mut Output { out: &mut out, err: &mut err },
        );
        assert_eq!((exit, String::from_utf8(out).unwrap().as_str(), err.len()), (0, USAGE, 0));
    }

    #[test]
    fn worktree_arguments_are_ids_paths_or_names() {
        assert!(matches!(worktree_ref("01ARZ3NDEKTSV4RRFFQ69G5FAV"), WorktreeRef::Id(_)));
        assert_eq!(worktree_ref("."), WorktreeRef::Path(".".into()));
        assert_eq!(worktree_ref("fix-login"), WorktreeRef::Name("fix-login".into()));
    }

    #[test]
    fn mistakes_are_usage_errors() {
        for line in [
            "",
            "create fix",
            "create --base",
            "remove",
            "remove --forse x",
            "list extra",
            "salvage only-one",
            "frobnicate",
            "--config",
        ] {
            let error = parse_line(line).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Invalid, "{line}");
        }
    }

    use std::os::unix::net::UnixListener;
    use std::sync::Mutex;

    use hr_api::control::{
        AttachRefusal, AttachReply, CreateReply, DoctorReport, Finding, HelloReply, PrefetchReply,
        ProcessCounters, RemoveReply, StatsReply, Step, serve_connection,
    };
    use hr_common::{Slot, Tier, View, WorktreeState};
    use hr_worktree::git::ScriptedGit;

    const ID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

    fn info(state: WorktreeState) -> WorktreeInfo {
        let mounted = state == WorktreeState::Live;
        WorktreeInfo {
            id: ID.parse().unwrap(),
            name: "fix-login".into(),
            state,
            slot: Slot::new(7).filter(|_| mounted),
            path: mounted.then(|| PathBuf::from("/hr/wt/s007")),
            base: "deadbeef00000000000000000000000000000001".parse().unwrap(),
            view: View { contract: 1, uid: 1000, gid: 1000 },
            tier: Tier::Privileged,
            created_unix_ms: 1,
        }
    }

    fn health(mounted: bool, session_current: bool) -> HealthReply {
        HealthReply {
            worktree: info(WorktreeState::Live),
            mounted,
            session_current,
            snapfs_up: true,
        }
    }

    fn every_reply() -> Vec<Reply> {
        let step = |name: &str, dur_ns| Step { name: name.into(), dur_ns };
        let finding = |severity| Finding {
            check: "doctor.probe.overlay".into(),
            severity,
            message: "privileged: works".into(),
        };
        vec![
            Reply::Hello(HelloReply {
                api_version: 1,
                agent_version: "0.0.0".into(),
                tier: Some(Tier::Privileged),
                session: Some(3),
                snapfs_up: true,
                server_up: false,
            }),
            Reply::Created(CreateReply {
                worktree: info(WorktreeState::Live),
                template_hit: true,
                net_requests: 0,
                steps: vec![step("request", 90_000), step("mount", 280_000)],
            }),
            Reply::Removed(RemoveReply {
                id: ID.parse().unwrap(),
                condemned: false,
                steps: vec![step("guard", 2_400_000)],
            }),
            Reply::Removed(RemoveReply { id: ID.parse().unwrap(), condemned: true, steps: vec![] }),
            Reply::Attached(AttachReply {
                attached: vec![info(WorktreeState::Live)],
                refused: vec![AttachRefusal {
                    id: ID.parse().unwrap(),
                    code: "worktree.hold_alive".into(),
                    message: "still held".into(),
                }],
            }),
            Reply::Attached(AttachReply { attached: vec![], refused: vec![] }),
            Reply::Detached { unmounted: 2, busy: vec![ID.parse().unwrap()] },
            Reply::List { worktrees: vec![info(WorktreeState::Live), info(WorktreeState::Parked)] },
            Reply::Health(health(true, true)),
            Reply::Prefetched(PrefetchReply {
                commit: "deadbeef00000000000000000000000000000001".parse().unwrap(),
                net_requests: 2,
                trees: 9000,
                blobs: 0,
                prewarmed: true,
                template: false,
            }),
            Reply::Doctor(DoctorReport {
                tier: None,
                kernel: "7.0.0-15".into(),
                findings: vec![finding(Severity::Ok), finding(Severity::Failure)],
            }),
            Reply::Stats(StatsReply {
                processes: vec![ProcessCounters {
                    process: "hyperrepod".into(),
                    up: true,
                    counters: [("create.count".to_owned(), 3), ("create.failed".to_owned(), 0)]
                        .into(),
                }],
                gauges: [("worktrees.live".to_owned(), 3)].into(),
            }),
            Reply::Done,
        ]
    }

    #[test]
    fn every_reply_has_a_text_form() {
        for reply in every_reply() {
            let text = render(&reply);
            assert!(text.ends_with('\n') && text.len() > 1, "{reply:?}");
            assert!(!text.contains("not implemented"), "{text}");
            // Text is not the JSON document.
            assert!(!text.starts_with('{'), "{text}");
        }
        // The lines scripts lean on.
        let texts: Vec<String> = every_reply().iter().map(render).collect();
        assert_eq!(texts[1], "/hr/wt/s007\n");
        assert_eq!(texts[2], format!("removed {ID} in 2.40 ms\n"));
        assert!(texts[3].contains("busy"));
        assert!(texts[4].contains(&format!("refused {ID}: worktree.hold_alive: still held")));
        assert!(texts[6].contains("the volume is not detached"));
        let list: Vec<&str> = texts[7].lines().collect();
        assert_eq!(list.len(), 3);
        assert!(list[0].starts_with("NAME") && list[0].ends_with("PATH"));
        assert!(list[1].contains("live") && list[1].ends_with("/hr/wt/s007"));
        assert!(list[2].contains("parked") && list[2].ends_with("(not mounted)"));
        assert!(texts[10].contains("FAIL  doctor.probe.overlay"));
        // Zero counters are left to `--json`.
        assert!(texts[11].contains("create.count 3") && !texts[11].contains("create.failed"));
    }

    #[test]
    fn exit_one_means_the_answer_is_no() {
        let codes: Vec<u8> = every_reply().iter().map(reply_exit).collect();
        // Attach with a refusal, detach with a busy worktree, doctor with
        // a failure.
        assert_eq!(codes, [0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 1, 0, 0]);
        for kind in ErrorKind::ALL {
            assert!(kind.exit_code() > EXIT_NO);
        }
    }

    #[test]
    fn paths_are_made_absolute_against_the_callers_directory() {
        let cwd = Path::new("/hr/wt/s007/src");
        let remove = parse_line("remove .").unwrap();
        let Command::Agent(request) = &remove.command else { panic!("not a request") };
        assert_eq!(
            localized(request, cwd),
            Request::Remove(RemoveRequest {
                worktree: WorktreeRef::Path("/hr/wt/s007/src".into()),
                force: false,
            })
        );
        let create = parse_line("create --base main --link ../mine").unwrap();
        let Command::Agent(request) = &create.command else { panic!("not a request") };
        let Request::Create(create) = localized(request, cwd) else { panic!("not a create") };
        assert_eq!(create.link, Some(PathBuf::from("/hr/wt/s007/src/../mine")));
        // Names, ids and absolute paths go as they are.
        for line in ["remove fix-login", &format!("fork {ID}"), "attach /hr/wt/s001"] {
            let Command::Agent(request) = parse_line(line).unwrap().command else {
                panic!("not a request")
            };
            assert_eq!(localized(&request, cwd), request, "{line}");
        }
    }

    /// A directory, a configuration that points into it, and an agent
    /// socket that answers from a script.
    struct Stage {
        dir: PathBuf,
        config: Config,
        asked: std::sync::Arc<Mutex<Vec<Request>>>,
    }

    impl Stage {
        /// Without an agent.
        fn new(name: &str) -> Stage {
            let dir = std::env::temp_dir().join(format!("hr-cli-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("run")).unwrap();
            let mut config = Config::default();
            config.node.run_dir = dir.join("run");
            config.node.state_dir = dir.join("node");
            config.node.slot_root = dir.join("wt");
            config.volume.path = dir.join("volume");
            Stage { dir, config, asked: std::sync::Arc::default() }
        }

        /// With an agent that answers each request from `script`, in
        /// order, one connection per request as `hr` makes them.
        fn with_agent(name: &str, script: Vec<Result<Reply, ErrorInfo>>) -> Stage {
            let stage = Stage::new(name);
            let listener = UnixListener::bind(stage.config.run_layout().agent_socket()).unwrap();
            let asked = std::sync::Arc::clone(&stage.asked);
            std::thread::spawn(move || {
                let mut script = script.into_iter();
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let _ = serve_connection(&mut stream, &mut |request: Request| {
                        asked.lock().unwrap().push(request);
                        script.next().unwrap_or(Err(ErrorInfo {
                            kind: ErrorKind::Internal,
                            code: "test.script_over".into(),
                            message: "no more replies".into(),
                        }))
                    });
                }
            });
            stage
        }

        /// Run one command line: the exit code, stdout and stderr.
        fn run(&self, line: &str, git: &ScriptedGit, cwd: &Path) -> (u8, String, String) {
            let invocation = parse_line(line).unwrap();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let exit = execute(
                &invocation,
                &self.config,
                git,
                cwd,
                &mut Output { out: &mut out, err: &mut err },
            );
            (exit, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
        }
    }

    impl Drop for Stage {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_command_is_one_request_and_one_printed_reply() {
        let created = every_reply().remove(1);
        let refused = ErrorInfo {
            kind: ErrorKind::Refused,
            code: "worktree.work_exists".into(),
            message: "worktree holds work".into(),
        };
        let doctor = every_reply().remove(10);
        let stage = Stage::with_agent(
            "agent",
            vec![
                Ok(created.clone()),
                Ok(created.clone()),
                Err(refused.clone()),
                Err(refused),
                Ok(doctor),
            ],
        );
        let git = ScriptedGit::new();
        let cwd = Path::new("/somewhere");

        // Text: the path alone. JSON: the whole reply, one document.
        let (exit, out, err) = stage.run("create --base main fix-login", &git, cwd);
        assert_eq!((exit, out.as_str(), err.as_str()), (0, "/hr/wt/s007\n", ""));
        let (exit, out, err) = stage.run("--json create --base main fix-login", &git, cwd);
        assert_eq!((exit, err.as_str()), (0, ""));
        assert_eq!(serde_json::from_str::<Reply>(&out).unwrap(), created);

        // An error of the agent: its own code and kind, the kind's exit
        // code, stderr in text and a document on stdout in JSON.
        let (exit, out, err) = stage.run("remove fix-login", &git, cwd);
        assert_eq!(exit, ErrorKind::Refused.exit_code());
        assert_eq!(out, "");
        assert_eq!(err, "hr: worktree.work_exists (refused): worktree holds work\n");
        let (exit, out, err) = stage.run("--json remove fix-login", &git, cwd);
        assert_eq!((exit, err.as_str()), (ErrorKind::Refused.exit_code(), ""));
        let document: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(document["error"]["code"], "worktree.work_exists");
        assert_eq!(document["error"]["kind"], "refused");

        // A reply that says no exits 1 and is printed all the same.
        let (exit, out, _) = stage.run("doctor", &git, cwd);
        assert_eq!(exit, EXIT_NO);
        assert!(out.contains("FAIL"));

        let asked = stage.asked.lock().unwrap();
        assert_eq!(asked.len(), 5);
        assert!(
            matches!(&asked[0], Request::Create(create) if create.name.as_deref() == Some("fix-login"))
        );
        // No command ran git.
        assert!(git.calls().is_empty());
    }

    #[test]
    fn without_an_agent_a_command_fails_as_unavailable() {
        let stage = Stage::new("down");
        let git = ScriptedGit::new();
        let (exit, out, err) = stage.run("list", &git, Path::new("/"));
        assert_eq!((exit, out.as_str()), (ErrorKind::Unavailable.exit_code(), ""));
        assert!(err.starts_with("hr: control.io (unavailable): "), "{err}");
        let (exit, out, err) = stage.run("--json list", &git, Path::new("/"));
        assert_eq!((exit, err.as_str()), (ErrorKind::Unavailable.exit_code(), ""));
        let document: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(document["error"]["kind"], "unavailable");
        // What needs no agent works without one.
        let (exit, out, _) = stage.run("holder-args", &git, Path::new("/"));
        assert_eq!(exit, 0);
        assert!(out.starts_with("--run-dir "), "{out}");
    }

    #[test]
    fn status_is_truthful_where_stock_git_is_not() {
        let ok = |mounted, current| Ok::<_, ErrorInfo>(Reply::Health(health(mounted, current)));
        let stage = Stage::with_agent(
            "status",
            vec![
                ok(true, true),
                ok(true, true),
                ok(true, true),
                ok(true, false),
                ok(false, false),
                ok(true, true),
            ],
        );
        let cwd = Path::new("/hr/wt/s007/src");
        let git = ScriptedGit::new();

        // Clean: git printed nothing anywhere, the session is healthy.
        git.then(0, b"", b"");
        let (exit, out, err) = stage.run("status", &git, cwd);
        assert_eq!((exit, out.as_str(), err.as_str()), (0, "", ""));
        // The agent was asked about the caller's directory, and git ran
        // at the worktree's root with the status it wraps.
        assert_eq!(
            stage.asked.lock().unwrap()[0],
            Request::Health(WorktreeQuery { worktree: WorktreeRef::Path(cwd.to_path_buf()) })
        );
        assert_eq!(git.calls(), [["status", "--porcelain=v2"]]);

        // Dirty: git's output unchanged, exit 1.
        let dirty = "1 .M N... 100644 100644 100644 abc abc src/x.txt\n? new.txt\n";
        git.then(0, dirty.as_bytes(), b"");
        let (exit, out, err) = stage.run("status fix-login", &git, cwd);
        assert_eq!((exit, out.as_str(), err.as_str()), (EXIT_NO, dirty, ""));

        // git could not stat a path: it says so on stderr and exits 0
        // with a clean answer. That is not a clean tree.
        git.then(0, b"", b"error: cannot stat 'src/y': Input/output error\n");
        let (exit, out, err) = stage.run("status", &git, cwd);
        assert_eq!((exit, out.as_str()), (EXIT_NO, ""));
        assert!(err.starts_with("error: cannot stat 'src/y'"), "{err}");
        assert!(err.contains("hr: this status cannot be trusted: git status wrote to stderr"));

        // A session that is gone: git may answer from caches, and the
        // answer is not vouched for.
        git.then(0, b"", b"");
        let (exit, _, err) = stage.run("status", &git, cwd);
        assert_eq!(exit, EXIT_NO);
        assert!(err.contains("session that is gone"), "{err}");

        // Not mounted: whatever git says there is not vouched for.
        let before = git.calls().len();
        let (exit, _, err) = stage.run("--json status", &git, cwd);
        assert_eq!((exit, err.as_str()), (EXIT_NO, ""));
        assert_eq!(git.calls().len(), before + 1);

        // JSON: one document with the verdict.
        git.then(0, dirty.as_bytes(), b"");
        let (exit, out, err) = stage.run("--json status", &git, cwd);
        assert_eq!((exit, err.as_str()), (EXIT_NO, ""));
        let document: serde_json::Value = serde_json::from_str(&out).unwrap();
        let status = &document["status"];
        assert_eq!(
            (status["clean"].as_bool(), status["dirty"].as_bool(), status["trusted"].as_bool()),
            (Some(false), Some(true), Some(true))
        );
        assert_eq!(status["entries"].as_array().unwrap().len(), 2);
        assert_eq!(status["dir"], "/hr/wt/s007");
        assert_eq!(status["health"]["mounted"], true);
    }

    #[test]
    fn status_without_an_agent_is_never_clean() {
        let stage = Stage::new("status-down");
        let git = ScriptedGit::new();
        let cwd = Path::new("/hr/wt/s007");
        // git itself finds nothing wrong: still not a pass.
        git.then(0, b"", b"");
        let (exit, out, err) = stage.run("status", &git, cwd);
        assert_eq!((exit, out.as_str()), (ErrorKind::Unavailable.exit_code(), ""));
        assert!(err.contains("the agent did not vouch for the session"), "{err}");
        // git ran in the caller's directory, so its answer is shown.
        assert_eq!(git.calls().len(), 1);
        git.then(0, b"? new.txt\n", b"");
        let (exit, out, _) = stage.run("--json status", &git, cwd);
        assert_eq!(exit, ErrorKind::Unavailable.exit_code());
        let document: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(document["status"]["trusted"], false);
        assert_eq!(document["status"]["entries"][0], "? new.txt");
        // A worktree named by a name nobody can resolve: the agent's
        // absence is the error.
        let (exit, _, err) = stage.run("status fix-login", &git, cwd);
        assert_eq!(exit, ErrorKind::Unavailable.exit_code());
        assert!(err.starts_with("hr: control.io"), "{err}");

        // The status function itself: every doubt is named.
        let report = status(&git, None, Ok(health(true, true)));
        assert!(!report.trusted() && report.exit() == EXIT_NO);
        git.then(128, b"", b"fatal: not a git repository\n");
        let report = status(&git, Some(cwd), Ok(health(true, true)));
        assert_eq!(report.doubts.len(), 2, "{:?}", report.doubts);
        git.then_fail_to_start("no such binary");
        let report = status(&git, Some(cwd), Ok(health(true, true)));
        assert!(report.doubts[0].contains("did not run"), "{:?}", report.doubts);
    }
}
