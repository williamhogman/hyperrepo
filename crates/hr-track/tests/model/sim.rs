//! The simulation: a world, git on it, and the agent, driven one step
//! at a time, with the plain twin compared after every git command.

use std::collections::{BTreeMap, BTreeSet};

use hr_common::Token;
use hr_track::rules::RuleOptions;

use super::agent::{Agent, Mutation};
use super::git::{Cmd, Git, Hook, Mode, Report, Violation};
use super::world::{FsOp, Node, P, World};

/// How a simulation is set up.
#[derive(Debug, Clone)]
pub(crate) struct Config {
    /// The snapshot.
    pub(crate) lower: BTreeMap<P, Node>,
    /// Directory names the root `.gitignore` ignores at the start.
    pub(crate) ignored: BTreeSet<P>,
    /// The configured untracked mode.
    pub(crate) mode: Mode,
    /// Granularity of file system time stamps, in nanoseconds.
    pub(crate) tick: u64,
    /// The S2 fallback switch.
    pub(crate) options: RuleOptions,
    /// A rule to break.
    pub(crate) mutation: Option<Mutation>,
}

/// One step of a simulation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// A tool changes the working tree.
    Fs(FsOp),
    /// Time passes, in nanoseconds.
    Wait(u64),
    /// A git command.
    Git {
        cmd: Cmd,
        hook: Hook,
        /// `-c core.untrackedCache=false`.
        cache_off: bool,
        /// Whether a command that need not write the index does
        /// (`GIT_OPTIONAL_LOCKS`, a lock held by another process).
        persist: bool,
        /// Changes made between the hook's answer and git's look at the
        /// tree. Only for commands that change nothing themselves; the
        /// output of such a command is not compared, because a plain
        /// status racing with a writer has no single right answer.
        during: Vec<FsOp>,
    },
    /// The realtime clock is stepped, in nanoseconds.
    ClockJump(i64),
    /// The machine reboots; `lose` drops the seen set's unsynced paths.
    Reboot { lose: bool },
    /// The volume is detached and attached again.
    Reattach { lose: bool },
    /// The agent restarts.
    AgentRestart,
    /// The worktree is forked and the run continues in the fork.
    /// `reset_token` gives the copied index a token that is never
    /// current; without it the index keeps its source's token.
    Fork { reset_token: bool },
}

pub(crate) struct Sim {
    pub(crate) world: World,
    pub(crate) git: Git,
    pub(crate) agent: Agent,
    /// Git commands whose results were compared with the twin.
    pub(crate) compared: u64,
    /// The last status printed.
    pub(crate) last_report: Option<Report>,
}

impl Sim {
    pub(crate) fn new(config: &Config) -> Sim {
        let mut world = World::new(config.lower.clone(), config.tick, config.ignored.clone());
        let agent = Agent::create(&mut world, config.options, config.mutation);
        let git = Git::new(&world, config.mode, agent.creation_token());
        Sim { world, git, agent, compared: 0, last_report: None }
    }

    /// Apply one step. `Err` is a difference from the plain twin, or a
    /// defect of the model itself.
    pub(crate) fn step(&mut self, step: &Step) -> Result<(), Violation> {
        match step {
            Step::Fs(op) => {
                self.world.apply(op);
            }
            Step::Wait(ns) => self.world.clock.advance(*ns),
            Step::ClockJump(delta) => self.world.clock.step_realtime(*delta),
            Step::Reboot { lose } => {
                self.world.clock.reboot();
                self.agent.restart();
                let keep = !*lose;
                self.agent.lose_page_cache(&self.world, |_| keep);
            }
            Step::Reattach { lose } => {
                self.agent.attach += 1;
                let keep = !*lose;
                self.agent.lose_page_cache(&self.world, |_| keep);
            }
            Step::AgentRestart => self.agent.restart(),
            Step::Fork { reset_token } => {
                self.agent.fork(&self.world);
                if *reset_token {
                    let token = Token::never_current(self.agent.id);
                    self.git.disk.token = Some(token.encode().to_vec());
                }
            }
            Step::Git { cmd, hook, cache_off, persist, during } => {
                let entries = self.git.disk.entries.clone();
                let (world, agent) = (&self.world, &mut self.agent);
                let started = self
                    .git
                    .start(*hook, *cache_off, &mut |token| agent.query(world, token, &entries));
                let observer = matches!(cmd, Cmd::Status { .. } | Cmd::Refresh);
                let mut raced = false;
                if observer {
                    for op in during {
                        raced |= self.world.apply(op);
                    }
                }
                let report = self.git.finish(started, cmd, &mut self.world, *persist, !raced)?;
                if !raced {
                    self.compared += 1;
                }
                if report.is_some() {
                    self.last_report = report;
                }
            }
        }
        self.world.check().map_err(Violation)
    }

    /// Apply steps until one fails: its position and what it found.
    pub(crate) fn run(config: &Config, steps: &[Step]) -> Result<Sim, (usize, Violation)> {
        let mut sim = Sim::new(config);
        sim.world.check().map_err(|error| (0, Violation(error)))?;
        for (at, step) in steps.iter().enumerate() {
            sim.step(step).map_err(|violation| (at, violation))?;
        }
        Ok(sim)
    }
}

/// A status in the configured mode, with the hook, written or not.
pub(crate) fn status(persist: bool) -> Step {
    Step::Git {
        cmd: Cmd::Status { flag_all: false },
        hook: Hook::Asked,
        cache_off: false,
        persist,
        during: Vec::new(),
    }
}

/// A command with the hook, the index written when it must be.
pub(crate) fn git(cmd: Cmd) -> Step {
    Step::Git { cmd, hook: Hook::Asked, cache_off: false, persist: true, during: Vec::new() }
}

pub(crate) fn p(path: &str) -> P {
    path.as_bytes().to_vec()
}

/// A tree from a list: a path that ends in `/` is a directory.
pub(crate) fn tree(paths: &[&str]) -> BTreeMap<P, Node> {
    let mut out = BTreeMap::new();
    for (at, path) in paths.iter().enumerate() {
        match path.strip_suffix('/') {
            Some(dir) => out.insert(p(dir), Node::Dir(0)),
            None => out.insert(p(path), Node::File(at as u64 + 1)),
        };
    }
    out
}

/// A step as one line, with paths as text: what a failure prints.
pub(crate) fn describe(step: &Step) -> String {
    let text = |path: &P| String::from_utf8_lossy(path).into_owned();
    let list = |paths: &[P]| paths.iter().map(text).collect::<Vec<_>>().join(" ");
    let fs = |op: &FsOp| match op {
        FsOp::Write(path) => format!("write {}", text(path)),
        FsOp::Replace(path) => format!("replace {}", text(path)),
        FsOp::Delete(path) => format!("delete {}", text(path)),
        FsOp::Mkdir(path) => format!("mkdir {}", text(path)),
        FsOp::RemoveTree(path) => format!("rm -r {}", text(path)),
        FsOp::RenameFile(from, to) => format!("mv {} {}", text(from), text(to)),
        FsOp::RenameDir(from, to) => format!("mv dir {} {}", text(from), text(to)),
        FsOp::CopyUp(path) => format!("open for write {}", text(path)),
        FsOp::SetIgnore(name, on) => format!("ignore {} = {on}", text(name)),
    };
    match step {
        Step::Fs(op) => fs(op),
        Step::Wait(ns) => format!("wait {ns} ns"),
        Step::ClockJump(ns) => format!("clock jumps {ns} ns"),
        Step::Reboot { lose } => format!("reboot (lose the seen set: {lose})"),
        Step::Reattach { lose } => format!("reattach (lose the seen set: {lose})"),
        Step::AgentRestart => "agent restart".to_owned(),
        Step::Fork { reset_token } => format!("fork (reset the token: {reset_token})"),
        Step::Git { cmd, hook, cache_off, persist, during } => {
            let cmd = match cmd {
                Cmd::Status { flag_all: false } => "status".to_owned(),
                Cmd::Status { flag_all: true } => "status -uall".to_owned(),
                Cmd::Refresh => "refresh".to_owned(),
                Cmd::AddUpdate => "add -u".to_owned(),
                Cmd::AddAll => "add -A".to_owned(),
                Cmd::Add(path) => format!("add {}", text(path)),
                Cmd::RmCached(path) => format!("rm --cached {}", text(path)),
                Cmd::Checkout { write, delete, force } => {
                    format!(
                        "checkout (force {force}) write [{}] delete [{}]",
                        list(write),
                        list(delete)
                    )
                }
            };
            let during: Vec<String> = during.iter().map(fs).collect();
            format!(
                "git {cmd} [hook {hook:?}, cache off {cache_off}, persist {persist}, during {during:?}]"
            )
        }
    }
}
