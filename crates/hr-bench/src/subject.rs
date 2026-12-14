//! Subjects: what a workload runs against.
//!
//! A workload never knows whether it measures a plain checkout, a btrfs
//! snapshot or hyperrepo: it asks a [`Subject`] for a worktree, runs the
//! same tools in it, and asks for it to be removed. Two kinds exist:
//!
//! - [`CommandSubject`]: described by shell snippets in a small TOML file
//!   ([`CommandSpec`]). The two control arms are such files, built in:
//!   `subjects/plain.toml` (stock `git worktree add` on a local file
//!   system) and `subjects/btrfs.toml` (a btrfs snapshot worktree). Any
//!   other substrate that a shell can drive is a file given with
//!   `--subject`.
//! - [`AgentSubject`]: hyperrepo, through the agent socket. It sends the
//!   requests `hr create`, `hr remove`, `hr stats`, `hr detach`,
//!   `hr attach` and `hr prefetch` send (`hr_api::control`), and nothing
//!   else: the harness links no product internals. Creation is timed
//!   from the request to the reply, which is what B-CREATE-WARM bounds.
//!
//! Counters are whatever `hr stats` reports. A subject without a daemon
//! has none, and a counter that is not reported is absent, never zero:
//! a budget that reads it then has no result and fails.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use hr_api::control::{
    AgentClient, AttachRequest, CreateRequest, PrefetchRequest, RemoveRequest, Reply, Request,
    StatsReply, WorktreeRef,
};
use hr_common::{Counter, RunLayout, SnapshotId, WorktreeId};
use serde::Deserialize;

use crate::BenchError;
use crate::measure::{self, Ran};
use crate::result::Arm;
use crate::syscalls::{Strace, SyscallCounts};

/// The built-in plain control arm.
pub const PLAIN_SPEC: &str = include_str!("../subjects/plain.toml");
/// The built-in btrfs snapshot control arm.
pub const BTRFS_SPEC: &str = include_str!("../subjects/btrfs.toml");

/// How long the harness waits for the agent. A create at a commit the
/// node does not hold fetches trees.
const AGENT_TIMEOUT: Duration = Duration::from_secs(300);

/// A worktree a subject made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    /// Its name, unique in the run.
    pub name: String,
    /// Its root.
    pub path: PathBuf,
    /// The commit it was made at.
    pub commit: String,
    /// The hyperrepo id, when the subject is hyperrepo.
    pub id: Option<WorktreeId>,
    /// The snapshot below it, when the subject is hyperrepo.
    pub snapshot: Option<SnapshotId>,
}

/// A finished creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    /// The worktree.
    pub worktree: Worktree,
    /// Request until reply, or spawn until exit for a command.
    pub wall: Duration,
    /// Network requests the creation made, when the subject reports
    /// them.
    pub net_requests: Option<u64>,
    /// Whether the index came from a template, when the subject reports
    /// it.
    pub template_hit: Option<bool>,
}

/// What to make present before a workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prefetch {
    /// Fetch every blob, not only the trees.
    pub blobs: bool,
    /// Walk the commit through the mount afterwards.
    pub prewarm: bool,
    /// Bake the index template afterwards.
    pub template: bool,
}

/// What a prefetch did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prefetched {
    /// Network requests made.
    pub net_requests: u64,
}

/// One reading of every counter a subject exports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CounterReading {
    /// Counters by name, summed over the processes that answered.
    pub counters: BTreeMap<String, u64>,
    /// Gauges by name.
    pub gauges: BTreeMap<String, u64>,
    /// Processes that did not answer. Their counters are absent.
    pub down: Vec<String>,
}

impl CounterReading {
    /// Flatten a `hr stats` reply. `snapfs.roundtrips` is taken as
    /// reported; when it is not reported and every opcode counter is, it
    /// is their sum.
    #[must_use]
    pub fn from_stats(stats: &StatsReply) -> CounterReading {
        let mut reading = CounterReading { gauges: stats.gauges.clone(), ..Default::default() };
        for process in &stats.processes {
            if !process.up {
                reading.down.push(process.process.clone());
                continue;
            }
            for (name, value) in &process.counters {
                *reading.counters.entry(name.clone()).or_default() += value;
            }
        }
        if !reading.counters.contains_key(Counter::SNAPFS_ROUNDTRIPS_NAME) {
            let parts: Option<Vec<u64>> = Counter::SNAPFS_ROUNDTRIPS
                .iter()
                .map(|counter| reading.counters.get(counter.name()).copied())
                .collect();
            if let Some(parts) = parts {
                reading
                    .counters
                    .insert(Counter::SNAPFS_ROUNDTRIPS_NAME.to_owned(), parts.iter().sum());
            }
        }
        reading
    }

    /// What one counter grew by since an earlier reading. `None` when
    /// either reading lacks it: an unexported counter has no value.
    #[must_use]
    pub fn since(&self, earlier: &CounterReading, name: &str) -> Option<u64> {
        let now = self.counters.get(name)?;
        let then = earlier.counters.get(name)?;
        Some(now.saturating_sub(*then))
    }
}

/// What a workload runs against.
pub trait Subject: std::fmt::Debug + Send + Sync {
    /// A short name: `plain`, `btrfs`, `hyperrepo`, or a spec's file
    /// stem.
    fn label(&self) -> &str;

    /// The arm its results are recorded under.
    fn arm(&self) -> Arm;

    /// Whether creation does work per file. Such a subject gets few
    /// samples and never many worktrees at once.
    fn per_file_create(&self) -> bool;

    /// Make whatever creation needs. Once per run, before any workload.
    fn setup(&self) -> Result<(), BenchError>;

    /// Remove everything `setup` and creations left. Once per run.
    fn teardown(&self) -> Result<(), BenchError>;

    /// Make a worktree at `commit`, HEAD detached.
    fn create(&self, commit: &str, name: &str) -> Result<Created, BenchError>;

    /// The same, with the system calls of the creation counted.
    fn create_traced(
        &self,
        commit: &str,
        name: &str,
        strace: &Strace,
    ) -> Result<(Created, SyscallCounts), BenchError>;

    /// Remove a worktree, dirty or not. Returns request until reply.
    fn remove(&self, worktree: &Worktree) -> Result<Duration, BenchError>;

    /// Read the counters. `None`: the subject has no daemon to count.
    fn counters(&self) -> Result<Option<CounterReading>, BenchError>;

    /// The directory of the snapshot below a worktree, on the snap mount
    /// itself. `None`: the subject has no such thing.
    fn snapshot_dir(&self, _worktree: &Worktree) -> Option<PathBuf> {
        None
    }

    /// Unmount every worktree and mount it again. `false`: the subject
    /// has no mount.
    fn remount(&self) -> Result<bool, BenchError> {
        Ok(false)
    }

    /// Make a commit present on the node. `None`: the subject has no
    /// node store.
    fn prefetch(&self, _commit: &str, _how: Prefetch) -> Result<Option<Prefetched>, BenchError> {
        Ok(None)
    }
}

/// A subject as shell snippets. `subjects/plain.toml` documents the
/// variables.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    /// The arm its results are recorded under.
    pub arm: Arm,
    /// Whether creation does work per file.
    #[serde(default)]
    pub per_file_create: bool,
    /// Runs once before the first creation.
    #[serde(default)]
    pub setup: Option<String>,
    /// Makes a worktree at `$HR_BENCH_WORKTREE`.
    pub create: String,
    /// Removes the worktree at `$HR_BENCH_WORKTREE`.
    pub remove: String,
    /// Runs once at the end.
    #[serde(default)]
    pub teardown: Option<String>,
    /// Prints the subject's counters as `hr --json stats` prints them.
    #[serde(default)]
    pub counters: Option<String>,
    /// Extra environment for every snippet. `${HR_BENCH_DIR}` and
    /// `${HR_BENCH_SOURCE}` in a value are replaced.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl CommandSpec {
    /// Parse a spec. An unknown key is a typo and an error.
    pub fn parse(text: &str) -> Result<CommandSpec, BenchError> {
        let spec: CommandSpec = toml::from_str(text)
            .map_err(|error| BenchError::Invalid(format!("subject spec: {error}")))?;
        if spec.create.trim().is_empty() || spec.remove.trim().is_empty() {
            return Err(BenchError::Invalid("subject spec: create and remove are required".into()));
        }
        Ok(spec)
    }
}

/// A subject driven by the snippets of a [`CommandSpec`].
#[derive(Debug, Clone)]
pub struct CommandSubject {
    label: String,
    spec: CommandSpec,
    dir: PathBuf,
    source: PathBuf,
    base: String,
}

impl CommandSubject {
    /// A subject that keeps everything below `dir`, makes worktrees from
    /// the bare repository `source`, and whose reference commit is
    /// `base`.
    #[must_use]
    pub fn new(label: &str, spec: CommandSpec, dir: &Path, source: &Path, base: &str) -> Self {
        CommandSubject {
            label: label.to_owned(),
            spec,
            dir: dir.to_path_buf(),
            source: source.to_path_buf(),
            base: base.to_owned(),
        }
    }

    /// The built-in plain control arm below `dir`.
    pub fn plain(dir: &Path, source: &Path, base: &str) -> Result<CommandSubject, BenchError> {
        Ok(CommandSubject::new("plain", CommandSpec::parse(PLAIN_SPEC)?, dir, source, base))
    }

    /// The built-in btrfs snapshot arm below `dir`, a directory on a
    /// btrfs volume.
    pub fn btrfs(dir: &Path, source: &Path, base: &str) -> Result<CommandSubject, BenchError> {
        Ok(CommandSubject::new("btrfs", CommandSpec::parse(BTRFS_SPEC)?, dir, source, base))
    }

    fn worktree_path(&self, name: &str) -> PathBuf {
        self.dir.join("wt").join(name)
    }

    /// One snippet as a command, in the hermetic environment.
    fn snippet(&self, script: &str, extra: &[(&str, &std::ffi::OsStr)]) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script).current_dir(&self.dir);
        measure::hermetic(&mut command);
        command
            .env("HR_BENCH_DIR", &self.dir)
            .env("HR_BENCH_SOURCE", &self.source)
            .env("HR_BENCH_BASE", &self.base);
        for (name, value) in &self.spec.env {
            let value = value
                .replace("${HR_BENCH_DIR}", &self.dir.to_string_lossy())
                .replace("${HR_BENCH_SOURCE}", &self.source.to_string_lossy());
            command.env(name, value);
        }
        for (name, value) in extra {
            command.env(name, value);
        }
        command
    }

    fn judge(&self, step: &'static str, ran: Ran) -> Result<Ran, BenchError> {
        if ran.output.status.success() {
            Ok(ran)
        } else {
            Err(BenchError::Subject { subject: self.label.clone(), step, detail: ran.failure() })
        }
    }

    fn create_command(&self, commit: &str, name: &str) -> (Command, Worktree) {
        let path = self.worktree_path(name);
        let command = self.snippet(
            &self.spec.create,
            &[
                ("HR_BENCH_COMMIT", commit.as_ref()),
                ("HR_BENCH_WORKTREE", path.as_os_str()),
                ("HR_BENCH_NAME", name.as_ref()),
            ],
        );
        let worktree = Worktree {
            name: name.to_owned(),
            path,
            commit: commit.to_owned(),
            id: None,
            snapshot: None,
        };
        (command, worktree)
    }

    fn created(&self, ran: Ran, worktree: Worktree) -> Result<Created, BenchError> {
        let ran = self.judge("create", ran)?;
        if !worktree.path.is_dir() {
            return Err(BenchError::Subject {
                subject: self.label.clone(),
                step: "create",
                detail: format!("no worktree at {}", worktree.path.display()),
            });
        }
        Ok(Created { worktree, wall: ran.wall, net_requests: None, template_hit: None })
    }
}

impl Subject for CommandSubject {
    fn label(&self) -> &str {
        &self.label
    }

    fn arm(&self) -> Arm {
        self.spec.arm
    }

    fn per_file_create(&self) -> bool {
        self.spec.per_file_create
    }

    fn setup(&self) -> Result<(), BenchError> {
        measure::make_dir(&self.dir)?;
        if let Some(script) = &self.spec.setup {
            self.judge("setup", measure::run(&mut self.snippet(script, &[]))?)?;
        }
        Ok(())
    }

    fn teardown(&self) -> Result<(), BenchError> {
        if let Some(script) = &self.spec.teardown {
            self.judge("teardown", measure::run(&mut self.snippet(script, &[]))?)?;
        }
        Ok(())
    }

    fn create(&self, commit: &str, name: &str) -> Result<Created, BenchError> {
        let (mut command, worktree) = self.create_command(commit, name);
        self.created(measure::run(&mut command)?, worktree)
    }

    fn create_traced(
        &self,
        commit: &str,
        name: &str,
        strace: &Strace,
    ) -> Result<(Created, SyscallCounts), BenchError> {
        let (command, worktree) = self.create_command(commit, name);
        let (ran, counts) = strace.count(&command)?;
        Ok((self.created(ran, worktree)?, counts))
    }

    fn remove(&self, worktree: &Worktree) -> Result<Duration, BenchError> {
        let mut command = self.snippet(
            &self.spec.remove,
            &[
                ("HR_BENCH_WORKTREE", worktree.path.as_os_str()),
                ("HR_BENCH_NAME", worktree.name.as_ref()),
            ],
        );
        Ok(self.judge("remove", measure::run(&mut command)?)?.wall)
    }

    fn counters(&self) -> Result<Option<CounterReading>, BenchError> {
        let Some(script) = &self.spec.counters else { return Ok(None) };
        let ran = self.judge("counters", measure::run(&mut self.snippet(script, &[]))?)?;
        let bad = |error: serde_json::Error| BenchError::Subject {
            subject: self.label.clone(),
            step: "counters",
            detail: format!("not the JSON of hr stats: {error}"),
        };
        // `hr --json stats` prints the reply; a bare stats object is
        // accepted too.
        let stats = match serde_json::from_slice::<Reply>(&ran.output.stdout) {
            Ok(Reply::Stats(stats)) => stats,
            _ => serde_json::from_slice::<StatsReply>(&ran.output.stdout).map_err(bad)?,
        };
        Ok(Some(CounterReading::from_stats(&stats)))
    }
}

/// hyperrepo, through the agent socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSubject {
    socket: PathBuf,
    agent_pid: Option<u32>,
}

impl AgentSubject {
    /// The agent that listens on `socket`. `agent_pid` is its process
    /// id, needed only to count its system calls.
    #[must_use]
    pub fn new(socket: &Path, agent_pid: Option<u32>) -> AgentSubject {
        AgentSubject { socket: socket.to_path_buf(), agent_pid }
    }

    fn failed(step: &'static str, detail: impl std::fmt::Display) -> BenchError {
        BenchError::Subject { subject: "hyperrepo".into(), step, detail: detail.to_string() }
    }

    fn connect(&self, step: &'static str) -> Result<AgentClient, BenchError> {
        AgentClient::connect(&self.socket, Some(AGENT_TIMEOUT))
            .map_err(|error| AgentSubject::failed(step, error))
    }

    /// One request on a connection of its own, as `hr` makes it. The
    /// time is request until reply: the connection is made before.
    fn call(&self, step: &'static str, request: &Request) -> Result<(Reply, Duration), BenchError> {
        let mut client = self.connect(step)?;
        let started = Instant::now();
        let reply = client.call(request).map_err(|error| AgentSubject::failed(step, error))?;
        Ok((reply, started.elapsed()))
    }

    fn create_request(commit: &str, name: &str) -> Request {
        Request::Create(CreateRequest {
            base: commit.to_owned(),
            branch: None,
            name: Some(name.to_owned()),
            link: None,
        })
    }

    fn created(
        commit: &str,
        name: &str,
        reply: Reply,
        wall: Duration,
    ) -> Result<Created, BenchError> {
        let Reply::Created(reply) = reply else {
            return Err(AgentSubject::failed("create", format!("unexpected reply {reply:?}")));
        };
        let info = reply.worktree;
        let Some(path) = info.path else {
            return Err(AgentSubject::failed("create", "the new worktree holds no slot"));
        };
        Ok(Created {
            worktree: Worktree {
                name: name.to_owned(),
                path,
                commit: commit.to_owned(),
                id: Some(info.id),
                snapshot: Some(SnapshotId { view: info.view, commit: info.base }),
            },
            wall,
            net_requests: Some(reply.net_requests),
            template_hit: Some(reply.template_hit),
        })
    }
}

impl Subject for AgentSubject {
    fn label(&self) -> &str {
        "hyperrepo"
    }

    fn arm(&self) -> Arm {
        Arm::Hyperrepo
    }

    fn per_file_create(&self) -> bool {
        false
    }

    fn setup(&self) -> Result<(), BenchError> {
        // The stack is not the harness's to start. It must answer.
        match self.call("hello", &Request::Hello)?.0 {
            Reply::Hello(hello) if hello.tier.is_some() => Ok(()),
            Reply::Hello(_) => Err(AgentSubject::failed("hello", "the agent has no usable tier")),
            other => Err(AgentSubject::failed("hello", format!("unexpected reply {other:?}"))),
        }
    }

    fn teardown(&self) -> Result<(), BenchError> {
        Ok(())
    }

    fn create(&self, commit: &str, name: &str) -> Result<Created, BenchError> {
        let (reply, wall) = self.call("create", &AgentSubject::create_request(commit, name))?;
        AgentSubject::created(commit, name, reply, wall)
    }

    fn create_traced(
        &self,
        commit: &str,
        name: &str,
        strace: &Strace,
    ) -> Result<(Created, SyscallCounts), BenchError> {
        let pid = self.agent_pid.ok_or_else(|| {
            BenchError::Unsupported(
                "counting the agent's system calls needs its process id (--agent-pid)".into(),
            )
        })?;
        let attached = strace.attach(pid)?;
        let outcome = self.call("create", &AgentSubject::create_request(commit, name));
        let counts = attached.finish()?;
        let (reply, wall) = outcome?;
        Ok((AgentSubject::created(commit, name, reply, wall)?, counts))
    }

    fn remove(&self, worktree: &Worktree) -> Result<Duration, BenchError> {
        let reference = match worktree.id {
            Some(id) => WorktreeRef::Id(id),
            None => WorktreeRef::Path(worktree.path.clone()),
        };
        let request = Request::Remove(RemoveRequest { worktree: reference, force: true });
        match self.call("remove", &request)? {
            (Reply::Removed(_), wall) => Ok(wall),
            (other, _) => {
                Err(AgentSubject::failed("remove", format!("unexpected reply {other:?}")))
            }
        }
    }

    fn counters(&self) -> Result<Option<CounterReading>, BenchError> {
        match self.call("stats", &Request::Stats)?.0 {
            Reply::Stats(stats) => Ok(Some(CounterReading::from_stats(&stats))),
            other => Err(AgentSubject::failed("stats", format!("unexpected reply {other:?}"))),
        }
    }

    fn snapshot_dir(&self, worktree: &Worktree) -> Option<PathBuf> {
        let run = RunLayout::new(self.socket.parent()?);
        Some(run.snapshot(worktree.snapshot.as_ref()?))
    }

    fn remount(&self) -> Result<bool, BenchError> {
        match self.call("detach", &Request::Detach)?.0 {
            Reply::Detached { busy, .. } if busy.is_empty() => {}
            other => {
                return Err(AgentSubject::failed("detach", format!("not detached: {other:?}")));
            }
        }
        match self.call("attach", &Request::Attach(AttachRequest { worktree: None }))?.0 {
            Reply::Attached(attached) if attached.refused.is_empty() => Ok(true),
            other => Err(AgentSubject::failed("attach", format!("not attached: {other:?}"))),
        }
    }

    fn prefetch(&self, commit: &str, how: Prefetch) -> Result<Option<Prefetched>, BenchError> {
        let request = Request::Prefetch(PrefetchRequest {
            base: commit.to_owned(),
            blobs: how.blobs,
            prewarm: how.prewarm,
            template: how.template,
        });
        match self.call("prefetch", &request)?.0 {
            Reply::Prefetched(reply) => Ok(Some(Prefetched { net_requests: reply.net_requests })),
            other => Err(AgentSubject::failed("prefetch", format!("unexpected reply {other:?}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use hr_api::control::ProcessCounters;

    use super::*;

    fn process(name: &str, up: bool, counters: &[(&str, u64)]) -> ProcessCounters {
        ProcessCounters {
            process: name.into(),
            up,
            counters: counters.iter().map(|(name, value)| ((*name).to_owned(), *value)).collect(),
        }
    }

    #[test]
    fn the_built_in_specs_parse() {
        let plain = CommandSpec::parse(PLAIN_SPEC).unwrap();
        assert_eq!((plain.arm, plain.per_file_create), (Arm::PlainExt4, true));
        let btrfs = CommandSpec::parse(BTRFS_SPEC).unwrap();
        assert_eq!((btrfs.arm, btrfs.per_file_create), (Arm::BtrfsSnapshot, false));
        assert!(btrfs.counters.is_none() && btrfs.setup.is_some());
    }

    #[test]
    fn specs_that_break_a_rule_are_refused() {
        for bad in [
            // A typo is not a default.
            "arm = \"plain_ext4\"\ncreate = \"x\"\nremove = \"y\"\ncraete = \"z\"\n",
            // Both commands are required, and not blank.
            "arm = \"plain_ext4\"\ncreate = \"x\"\n",
            "arm = \"plain_ext4\"\ncreate = \" \"\nremove = \"y\"\n",
            // The arm is one of three.
            "arm = \"zfs\"\ncreate = \"x\"\nremove = \"y\"\n",
        ] {
            assert!(matches!(CommandSpec::parse(bad), Err(BenchError::Invalid(_))), "{bad}");
        }
    }

    #[test]
    fn counters_are_summed_and_absent_ones_stay_absent() {
        let stats = StatsReply {
            processes: vec![
                process("hyperrepod", true, &[("create.count", 2), ("events.dropped", 0)]),
                process("snapfs", true, &[("snapfs.roundtrips", 9), ("events.dropped", 1)]),
                process("hr-holder", false, &[("holder.resends", 5)]),
            ],
            gauges: [("worktrees.live".to_owned(), 3)].into(),
        };
        let earlier = CounterReading::from_stats(&stats);
        assert_eq!(earlier.down, ["hr-holder"]);
        assert_eq!(earlier.counters["events.dropped"], 1);
        assert_eq!(earlier.gauges["worktrees.live"], 3);
        let mut later = earlier.clone();
        later.counters.insert("snapfs.roundtrips".into(), 12);
        assert_eq!(later.since(&earlier, "snapfs.roundtrips"), Some(3));
        assert_eq!(later.since(&earlier, "create.count"), Some(0));
        // The holder is down: its counter has no value, not zero.
        assert_eq!(later.since(&earlier, "holder.resends"), None);
        assert_eq!(later.since(&earlier, "no.such.counter"), None);
    }

    #[test]
    fn roundtrips_are_derived_only_from_a_full_set() {
        let all: Vec<(&str, u64)> =
            Counter::SNAPFS_ROUNDTRIPS.iter().map(|counter| (counter.name(), 2)).collect();
        let stats = |counters: &[(&str, u64)]| StatsReply {
            processes: vec![process("snapfs", true, counters)],
            gauges: BTreeMap::new(),
        };
        let full = CounterReading::from_stats(&stats(&all));
        assert_eq!(
            full.counters[Counter::SNAPFS_ROUNDTRIPS_NAME],
            2 * Counter::SNAPFS_ROUNDTRIPS.len() as u64
        );
        // One opcode missing: no sum is better than a low one.
        let partial = CounterReading::from_stats(&stats(&all[1..]));
        assert!(!partial.counters.contains_key(Counter::SNAPFS_ROUNDTRIPS_NAME));
    }
}
