//! The reference workloads and the rig they run on.
//!
//! Each workload has an id, used in the `check` tables of
//! `bench/budgets.toml` and in results, and runs behind [`Workload`].
//! Headline budgets run on a large reference repository snapshot (`deadbeef`:
//! 100,000 entries); scale budgets on a synthetic tree of one million
//! files (R-PERF-REAL-WORKLOAD).
//!
//! A workload runs on every [`Subject`] of the [`Rig`], the plain control
//! first: the same commands, in a worktree the subject made. Today the
//! rig can hold the two control arms alone (a stock git worktree on a
//! local file system, and a btrfs snapshot worktree when a btrfs
//! directory is given); with an agent socket it holds hyperrepo too.
//! A wall-clock result of any other arm carries the plain arm's value
//! from the same run, or it is refused (R-PERF-ALWAYS-A-CONTROL-ARM).
//!
//! Counters are differences of two `hr stats` readings around the
//! measured step. A subject without a daemon has none: where a workload
//! measures only daemon requests, a control arm is skipped and the
//! report says so. Counts that git makes (`lstat`, content reads, index
//! writes) come from trace2 through the one reducer,
//! `hr_oracle::trace2`. Directories opened and the system calls of a
//! creation come from `strace`, because hooks and the agent are not git.
//!
//! On the rig (`dev/lima/hyperrepo.yaml`): data under
//! `/var/lib/hyperrepo`, every mount point under `/tmp`
//! (`hr_api::Config::rig`), the source a bare clone of the monorepo that
//! is never written. The harness runs as root there.

mod crawl;
mod create;
mod files;
mod status;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hr_oracle::trace2::Trace2Summary;

use crate::BenchError;
use crate::measure::{self, Ran, Tools};
use crate::result::{Arm, BenchResult, Kind, LOAD_CEILING, Machine, Percentiles};
use crate::subject::{AgentSubject, CommandSpec, CommandSubject, CounterReading, Created, Subject};
use crate::syscalls::{Strace, SyscallCounts};

/// Workload ids.
pub mod ids {
    /// `rg -j1 -l TODO` on a commit directory of the snap mount itself,
    /// repeated until two passes send equal counts
    /// (B-WARM-DAEMON-ROUNDTRIPS). Reads `snapfs.roundtrips`.
    pub const SNAP_RG_WARM: &str = "snap-rg-warm";
    /// `find` on a commit directory of the snap mount, likewise.
    pub const SNAP_FIND_WARM: &str = "snap-find-warm";
    /// `rg -j1 -l TODO` in a worktree, repeated until two passes send
    /// equal counts (B-WARM-WORKTREE-ROUNDTRIPS). Reads
    /// `snapfs.roundtrips`.
    pub const RG_WARM: &str = "rg-warm";
    /// `find` in a worktree, likewise.
    pub const FIND_WARM: &str = "find-warm";
    /// The first crawl of a second worktree at a crawled commit.
    pub const SECOND_WORKTREE: &str = "second-worktree";
    /// The first `rg -l TODO` at a pre-warmed commit.
    pub const PREWARMED_CRAWL: &str = "prewarmed-crawl";
    /// Scripted edits, saves and `mkdir -p` on cached paths.
    pub const WRITE_PATH: &str = "write-path";
    /// `hr create`, detached, template present; 1, 15 and 50 at once.
    pub const CREATE_WARM: &str = "create-warm";
    /// `hr create` on trees of 10k, 100k and 1M files under a system call
    /// counter: the counts must be equal.
    pub const CREATE_SYSCALLS: &str = "create-syscalls";
    /// Create until `git status --porcelain` is empty.
    pub const R0: &str = "r0";
    /// A vouched status in a clean worktree, under trace2 counters.
    pub const STATUS_CLEAN: &str = "status-clean";
    /// The forms of status an agent runs, each timed and counted:
    /// porcelain, without untracked files, version 2 with the branch,
    /// with the untracked cache, and `git diff --quiet`.
    pub const STATUS_FORMS: &str = "status-forms";
    /// A scripted agent session; share of `/` answers.
    pub const SLASH_SHARE: &str = "slash-share";
    /// The first status after an attach with files copied up in place.
    pub const ATTACH_STATUS: &str = "attach-status";
    /// `git switch -c` under an `opendir` counter.
    pub const GIT_OPENDIR: &str = "git-opendir";
    /// A cold `rg` with blobs absent.
    pub const MISS_CRAWL: &str = "miss-crawl";
    /// Making a pinned ref present from an empty store.
    pub const COLD_FETCH: &str = "cold-fetch";
    /// The first `rg -l TODO` in a new worktree at a crawled commit.
    pub const FIRST_CRAWL: &str = "first-crawl";
    /// The first `rg -l TODO` at a commit new to the node.
    pub const FRESH_CRAWL: &str = "fresh-crawl";
    /// `hr remove --force` with 512 MiB dirty.
    pub const REMOVE_FORCED: &str = "remove-forced";
    /// Page-cache growth when a second worktree reads the tree.
    pub const PAGECACHE_SHARE: &str = "pagecache-share";
    /// A vouched status after a 1,000-commit checkout.
    pub const STATUS_AGED: &str = "status-aged";
    /// Stock `git checkout --detach` across 100 and 1,000 first-parent
    /// commits in a new worktree.
    pub const CHECKOUT_DISTANCE: &str = "checkout-distance";
    /// 50 creations at once with 150 worktrees live (B-DENSITY-150).
    pub const DENSITY: &str = "density";
    /// Every workload id.
    pub const ALL: [&str; 24] = [
        SNAP_RG_WARM,
        SNAP_FIND_WARM,
        RG_WARM,
        FIND_WARM,
        SECOND_WORKTREE,
        PREWARMED_CRAWL,
        WRITE_PATH,
        CREATE_WARM,
        CREATE_SYSCALLS,
        R0,
        STATUS_CLEAN,
        STATUS_FORMS,
        SLASH_SHARE,
        ATTACH_STATUS,
        GIT_OPENDIR,
        MISS_CRAWL,
        COLD_FETCH,
        FIRST_CRAWL,
        FRESH_CRAWL,
        REMOVE_FORCED,
        PAGECACHE_SHARE,
        STATUS_AGED,
        CHECKOUT_DISTANCE,
        DENSITY,
    ];
}

/// The sizes of a run. The defaults are those the budgets name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Params {
    /// Samples of a latency on a subject whose creation is constant
    /// time.
    pub samples: u32,
    /// Samples on a subject whose creation writes every file: each costs
    /// seconds and the disk of a full checkout.
    pub costly_samples: u32,
    /// Timed runs of one git command.
    pub status_samples: u32,
    /// Timed passes of a warm crawl.
    pub crawl_samples: u32,
    /// Passes after which a crawl that has not reached equal counts is
    /// reported as not at a fixed point.
    pub fixed_point_passes: u32,
    /// Creations at once (B-CREATE-WARM).
    pub concurrency: Vec<u32>,
    /// Threads of a first crawl (B-FIRST-CRAWL-NEW-WORKTREE).
    pub crawl_threads: Vec<u32>,
    /// New worktrees crawled at once (B-FIRST-CRAWL-NEW-WORKTREE).
    pub parallel_worktrees: u32,
    /// First-parent distances of `checkout-distance`.
    pub distances: Vec<u32>,
    /// The first-parent distance of `status-aged` (B-STATUS-AGED).
    pub aged_distance: u32,
    /// Dirty data of `remove-forced`, in MiB (B-REMOVE).
    pub dirty_mib: u32,
    /// Live worktrees of `density` (B-DENSITY-150).
    pub density_live: u32,
    /// Creations at once of `density`.
    pub density_burst: u32,
    /// Files edited in place by `attach-status` and `write-path`.
    pub edits: u32,
    /// Rounds of the scripted session of `slash-share`.
    pub session_rounds: u32,
    /// Commits of trees of different sizes, as `(label, commit)`, for
    /// `create-syscalls` (B-CREATE-PERFILE-OPS).
    pub size_commits: Vec<(String, String)>,
    /// The commit of `fresh-crawl`. Default: one first-parent step back.
    pub fresh_commit: Option<String>,
    /// The commit of `prewarmed-crawl`. Default: two steps back.
    pub prewarm_commit: Option<String>,
    /// The commit of `miss-crawl`. Default: three steps back.
    pub miss_commit: Option<String>,
    /// Drop the page cache and dentries of the whole machine for the
    /// cold control of `fresh-crawl`. Needs root and disturbs every
    /// other user of the machine.
    pub drop_caches: bool,
}

impl Default for Params {
    fn default() -> Params {
        Params {
            samples: 200,
            costly_samples: 3,
            status_samples: 10,
            crawl_samples: 7,
            fixed_point_passes: 8,
            concurrency: vec![1, 15, 50],
            crawl_threads: vec![1, 12],
            parallel_worktrees: 8,
            distances: vec![100, 1000],
            aged_distance: 1000,
            dirty_mib: 512,
            density_live: 150,
            density_burst: 50,
            edits: 20,
            session_rounds: 20,
            size_commits: Vec::new(),
            fresh_commit: None,
            prewarm_commit: None,
            miss_commit: None,
            drop_caches: false,
        }
    }
}

/// What a rig is made from.
#[derive(Debug, Clone, PartialEq)]
pub struct RigConfig {
    /// A bare repository with the reference commit. Never written.
    pub source: PathBuf,
    /// The reference commit, as anything `git rev-parse` resolves.
    pub commit: String,
    /// A directory on a local file system (ext4 on the rig) for the
    /// plain control arm and the harness's scratch files.
    pub control_dir: PathBuf,
    /// A directory on a btrfs volume: adds the btrfs snapshot arm.
    pub btrfs_dir: Option<PathBuf>,
    /// The agent socket of a hyperrepo stack: adds the hyperrepo arm.
    pub agent_socket: Option<PathBuf>,
    /// The agent's process id, to count its system calls.
    pub agent_pid: Option<u32>,
    /// Further subjects, each a [`CommandSpec`] file.
    pub subject_specs: Vec<PathBuf>,
    /// The hyperrepo commit under test, for results.
    pub build_commit: String,
    /// The command line that reruns the measurement, for results.
    pub command: String,
    /// The programs to run.
    pub tools: Tools,
    /// The sizes.
    pub params: Params,
    /// Keep wall-clock results taken above the load ceiling, labelled
    /// as indications, instead of refusing them.
    pub indicative: bool,
    /// How long to wait for a quiet machine before each workload.
    pub quiet_wait: Duration,
    /// The machine to record instead of reading it: for tests.
    pub machine: Option<Machine>,
}

/// What a workload runs against: the subjects, set up, the plain
/// control first.
#[derive(Debug)]
pub struct Rig {
    /// The bare source repository.
    pub source: PathBuf,
    /// The reference commit, as a full id.
    pub commit: String,
    /// The hyperrepo commit under test, for results.
    pub build_commit: String,
    /// The command line that reruns the measurement.
    pub command: String,
    /// The programs to run.
    pub tools: Tools,
    /// The sizes.
    pub params: Params,
    indicative: bool,
    quiet_wait: Duration,
    machine: Option<Machine>,
    scratch: PathBuf,
    subjects: Vec<Box<dyn Subject>>,
    entries: OnceLock<u64>,
    closed: bool,
}

/// What one workload produced.
#[derive(Debug, Default)]
pub struct Report {
    /// The results. Each has passed `BenchResult::validate`.
    pub results: Vec<BenchResult>,
    /// Results that broke a rule and were not recorded, each with the
    /// rule.
    pub refused: Vec<BenchError>,
    /// What a reader of the results must know beside them: a subject
    /// the workload did not run on, with the reason, and a process whose
    /// counters are absent because it did not answer.
    pub notes: Vec<String>,
}

/// One reference workload.
pub trait Workload {
    /// The workload's id, one of [`ids`].
    fn id(&self) -> &'static str;

    /// Run the workload on every subject of the rig, the plain control
    /// first, so that every wall-clock result has its control from the
    /// same run. Every returned result has passed
    /// `BenchResult::validate`.
    fn run(&self, rig: &Rig) -> Result<Report, BenchError>;
}

type Body = fn(&Rig, &mut Recorder<'_>) -> Result<(), BenchError>;

/// Every workload: its id and its body.
const TABLE: [(&str, Body); 24] = [
    (ids::SNAP_RG_WARM, crawl::snap_rg_warm),
    (ids::SNAP_FIND_WARM, crawl::snap_find_warm),
    (ids::RG_WARM, crawl::rg_warm),
    (ids::FIND_WARM, crawl::find_warm),
    (ids::SECOND_WORKTREE, crawl::second_worktree),
    (ids::PREWARMED_CRAWL, crawl::prewarmed_crawl),
    (ids::WRITE_PATH, files::write_path),
    (ids::CREATE_WARM, create::create_warm),
    (ids::CREATE_SYSCALLS, create::create_syscalls),
    (ids::R0, create::r0),
    (ids::STATUS_CLEAN, status::status_clean),
    (ids::STATUS_FORMS, status::status_forms),
    (ids::SLASH_SHARE, files::slash_share),
    (ids::ATTACH_STATUS, status::attach_status),
    (ids::GIT_OPENDIR, status::git_opendir),
    (ids::MISS_CRAWL, crawl::miss_crawl),
    (ids::COLD_FETCH, crawl::cold_fetch),
    (ids::FIRST_CRAWL, crawl::first_crawl),
    (ids::FRESH_CRAWL, crawl::fresh_crawl),
    (ids::REMOVE_FORCED, files::remove_forced),
    (ids::PAGECACHE_SHARE, files::pagecache_share),
    (ids::STATUS_AGED, status::status_aged),
    (ids::CHECKOUT_DISTANCE, status::checkout_distance),
    (ids::DENSITY, create::density),
];

#[derive(Debug)]
struct Entry {
    id: &'static str,
    body: Body,
}

impl Workload for Entry {
    fn id(&self) -> &'static str {
        self.id
    }

    fn run(&self, rig: &Rig) -> Result<Report, BenchError> {
        let mut recorder = Recorder::new(rig, self.id);
        (self.body)(rig, &mut recorder)?;
        for subject in rig.subjects() {
            // A process that is down has no counters, and a budget that
            // reads them has no result: say why.
            let down = subject.counters()?.map(|reading| reading.down).unwrap_or_default();
            if !down.is_empty() {
                recorder.note(subject, &format!("no counters from {}", down.join(", ")));
            }
        }
        Ok(recorder.finish())
    }
}

/// The workload with this id.
pub fn by_id(id: &str) -> Result<Box<dyn Workload>, BenchError> {
    TABLE
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(id, body)| Box::new(Entry { id, body: *body }) as Box<dyn Workload>)
        .ok_or_else(|| {
            BenchError::Invalid(format!("unknown workload {id:?}; `hr-bench list` prints the ids"))
        })
}

/// The counter every round-trip budget reads.
pub(crate) const ROUNDTRIPS: &str = hr_common::Counter::SNAPFS_ROUNDTRIPS_NAME;

/// Worktree names are unique in a process.
static NEXT_NAME: AtomicU64 = AtomicU64::new(0);

impl Rig {
    /// Resolve the reference commit, build the subjects and set each
    /// up. A subject whose setup fails ends the run: the ones before it
    /// are torn down.
    pub fn open(config: RigConfig) -> Result<Rig, BenchError> {
        let scratch = config.control_dir.join("scratch");
        measure::make_dir(&scratch)?;
        let mut rig = Rig {
            source: config.source,
            commit: config.commit,
            build_commit: config.build_commit,
            command: config.command,
            tools: config.tools,
            params: config.params,
            indicative: config.indicative,
            quiet_wait: config.quiet_wait,
            machine: config.machine,
            scratch,
            subjects: Vec::new(),
            entries: OnceLock::new(),
            closed: false,
        };
        rig.commit = rig.resolve(&rig.commit)?;

        let mut subjects: Vec<Box<dyn Subject>> = Vec::new();
        let plain_dir = config.control_dir.join("plain");
        subjects.push(Box::new(CommandSubject::plain(&plain_dir, &rig.source, &rig.commit)?));
        if let Some(dir) = &config.btrfs_dir {
            let dir = dir.join("hr-bench-btrfs");
            subjects.push(Box::new(CommandSubject::btrfs(&dir, &rig.source, &rig.commit)?));
        }
        for path in &config.subject_specs {
            let text = std::fs::read_to_string(path).map_err(|source| BenchError::Io {
                op: "read",
                path: path.display().to_string(),
                source,
            })?;
            let label = path
                .file_stem()
                .map_or_else(|| "subject".to_owned(), |stem| stem.to_string_lossy().into_owned());
            let dir = config.control_dir.join(format!("subject-{label}"));
            let spec = CommandSpec::parse(&text)?;
            subjects.push(Box::new(CommandSubject::new(
                &label,
                spec,
                &dir,
                &rig.source,
                &rig.commit,
            )));
        }
        if let Some(socket) = &config.agent_socket {
            subjects.push(Box::new(AgentSubject::new(socket, config.agent_pid)));
        }
        for subject in subjects {
            let outcome = subject.setup();
            // Pushed before the outcome is judged: a setup that failed
            // half way is torn down with the others.
            rig.subjects.push(subject);
            if let Err(error) = outcome {
                let _ = rig.teardown();
                return Err(error);
            }
        }
        Ok(rig)
    }

    fn teardown(&mut self) -> Result<(), BenchError> {
        self.closed = true;
        let mut first = Ok(());
        for subject in self.subjects.iter().rev() {
            if let Err(error) = subject.teardown() {
                first = first.and(Err(error));
            }
        }
        let _ = std::fs::remove_dir_all(&self.scratch);
        first
    }

    /// Tear every subject down. The first failure is returned after all
    /// have been asked.
    pub fn close(mut self) -> Result<(), BenchError> {
        self.teardown()
    }

    /// The subjects, the plain control first.
    pub fn subjects(&self) -> impl Iterator<Item = &dyn Subject> {
        self.subjects.iter().map(AsRef::as_ref)
    }

    fn machine_now(&self) -> Machine {
        if let Some(machine) = &self.machine {
            return machine.clone();
        }
        if !self.quiet_wait.is_zero() {
            let _ = measure::wait_for_quiet(self.quiet_wait);
        }
        measure::machine()
    }

    pub(crate) fn name(&self) -> String {
        format!("hrb{}n{}", std::process::id(), NEXT_NAME.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn strace(&self) -> Strace {
        Strace { program: self.tools.strace.clone(), scratch: self.scratch.clone() }
    }

    /// A git command in a directory, in the hermetic environment.
    pub(crate) fn git(&self, dir: &Path) -> Command {
        let mut command = Command::new(&self.tools.git);
        command.current_dir(dir);
        measure::hermetic(&mut command);
        command
    }

    /// Run git in a directory and require success.
    pub(crate) fn git_ok(&self, dir: &Path, args: &[&str]) -> Result<Ran, BenchError> {
        measure::run_ok(self.git(dir).args(args))
    }

    /// Ask the source repository a question. Read only.
    pub(crate) fn source_git(&self, args: &[&str]) -> Result<String, BenchError> {
        let mut command = Command::new(&self.tools.git);
        measure::hermetic(&mut command);
        command.arg("--git-dir").arg(&self.source).args(args);
        Ok(measure::run_ok(&mut command)?.stdout())
    }

    /// The full id of the commit a revision names in the source. A
    /// subject is only ever given full ids.
    pub(crate) fn resolve(&self, revision: &str) -> Result<String, BenchError> {
        self.source_git(&["rev-parse", "--verify", &format!("{revision}^{{commit}}")])
    }

    /// The commit `distance` first-parent steps before the reference
    /// commit.
    pub(crate) fn first_parent(&self, distance: u32) -> Result<String, BenchError> {
        let skip = format!("--skip={distance}");
        let commit =
            self.source_git(&["rev-list", "--first-parent", "-n1", &skip, &self.commit])?;
        if commit.is_empty() {
            return Err(BenchError::Invalid(format!(
                "the history of {} does not reach {distance} first-parent commits back",
                self.source.display()
            )));
        }
        Ok(commit)
    }

    /// Paths that differ between two commits.
    pub(crate) fn changed_paths(&self, from: &str, to: &str) -> Result<u64, BenchError> {
        let names = self.source_git(&["diff", "--no-renames", "--name-only", from, to])?;
        Ok(names.lines().count() as u64)
    }

    /// Files in the tree of a commit.
    pub(crate) fn entries_of(&self, commit: &str) -> Result<u64, BenchError> {
        let names = self.source_git(&["ls-tree", "-r", "--name-only", commit])?;
        Ok(names.lines().count() as u64)
    }

    /// Files in the tree of the reference commit.
    pub(crate) fn entries(&self) -> Result<u64, BenchError> {
        if let Some(entries) = self.entries.get() {
            return Ok(*entries);
        }
        let entries = self.entries_of(&self.commit)?;
        Ok(*self.entries.get_or_init(|| entries))
    }

    /// `git status --porcelain` in a worktree: what it printed.
    pub(crate) fn status(&self, worktree: &Path) -> Result<String, BenchError> {
        Ok(self.git_ok(worktree, &["status", "--porcelain"])?.stdout())
    }

    /// Run a git command under trace2 and reduce what it reported. With
    /// `opendirs`, the same run is under `strace` too and the
    /// directories it opened in the worktree are counted; where `strace`
    /// does not exist that count is absent.
    pub(crate) fn traced(
        &self,
        worktree: &Path,
        args: &[&str],
        opendirs: bool,
    ) -> Result<Traced, BenchError> {
        let file = self.scratch.join(format!("trace2-{}", self.name()));
        let mut command = self.git(worktree);
        command.args(args).env("GIT_TRACE2_EVENT", &file).stdout(Stdio::null());
        let (ran, opendir) = if opendirs {
            match self.strace().opendirs(&command, worktree) {
                Ok((ran, count)) => (ran, Some(count)),
                Err(BenchError::Unsupported(_)) => (measure::run(&mut command)?, None),
                Err(error) => return Err(error),
            }
        } else {
            (measure::run(&mut command)?, None)
        };
        let stream = std::fs::read(&file).unwrap_or_default();
        let _ = std::fs::remove_file(&file);
        if !ran.output.status.success() {
            return Err(BenchError::Tool {
                tool: measure::display(&command),
                detail: ran.failure(),
            });
        }
        let trace = Trace2Summary::parse(&stream);
        if trace.commands.is_empty() || trace.malformed_lines > 0 {
            return Err(BenchError::Tool {
                tool: measure::display(&command),
                detail: format!(
                    "no usable trace2 stream ({} commands, {} malformed lines)",
                    trace.commands.len(),
                    trace.malformed_lines
                ),
            });
        }
        let count = |value: i64| u64::try_from(value).unwrap_or(0);
        Ok(Traced {
            wall: ran.wall,
            lstat: count(trace.refresh_lstats()),
            content_reads: count(trace.refresh_content_scans()),
            index_writes: trace.index_writes(),
            opendir,
        })
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if !self.closed {
            // A run that ended early still leaves nothing behind.
            let _ = self.teardown();
        }
    }
}

/// What git did in one traced command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Traced {
    /// Spawn until reaped. Not a latency sample when `opendir` is set:
    /// `strace` slows the command.
    pub(crate) wall: Duration,
    /// `lstat` calls of index refresh and preload.
    pub(crate) lstat: u64,
    /// Entries whose content git read to decide whether they changed.
    pub(crate) content_reads: u64,
    /// Times git wrote the index.
    pub(crate) index_writes: u64,
    /// Directories opened in the worktree, when counted.
    pub(crate) opendir: Option<u64>,
}

/// A time in milliseconds to the microsecond, a ratio to four places:
/// the clock resolves no more, and a result line stays readable.
fn rounded(value: f64, places: i32) -> f64 {
    let scale = 10_f64.powi(places);
    (value * scale).round() / scale
}

/// One condition of a result.
pub(crate) fn kv(key: &'static str, value: impl std::fmt::Display) -> (&'static str, String) {
    (key, value.to_string())
}

/// Collects the results of one workload and applies the rules.
#[derive(Debug)]
pub(crate) struct Recorder<'a> {
    rig: &'a Rig,
    workload: &'static str,
    machine: Machine,
    date: String,
    results: Vec<BenchResult>,
    controls: BTreeMap<String, f64>,
    notes: Vec<String>,
}

impl<'a> Recorder<'a> {
    fn new(rig: &'a Rig, workload: &'static str) -> Recorder<'a> {
        Recorder {
            rig,
            workload,
            machine: rig.machine_now(),
            date: measure::rfc3339_now(),
            results: Vec::new(),
            controls: BTreeMap::new(),
            notes: Vec::new(),
        }
    }

    fn result(
        &self,
        subject: &dyn Subject,
        metric: &str,
        value: f64,
        unit: &str,
        kind: Kind,
        conditions: &[(&'static str, String)],
    ) -> BenchResult {
        let mut all: BTreeMap<String, String> =
            conditions.iter().map(|(key, value)| ((*key).to_owned(), value.clone())).collect();
        all.insert("subject".to_owned(), subject.label().to_owned());
        BenchResult {
            metric: metric.to_owned(),
            value,
            unit: unit.to_owned(),
            kind,
            arm: subject.arm(),
            workload: self.workload.to_owned(),
            percentiles: None,
            control: None,
            indication: false,
            cold: Vec::new(),
            conditions: all,
            commit: self.rig.build_commit.clone(),
            machine: self.machine.clone(),
            command: self.rig.command.clone(),
            date: self.date.clone(),
        }
    }

    /// Record a deterministic count.
    pub(crate) fn counter(
        &mut self,
        subject: &dyn Subject,
        metric: &str,
        value: u64,
        unit: &str,
        conditions: &[(&'static str, String)],
    ) {
        // Counts stay far below 2^53: the conversion is exact.
        #[allow(clippy::cast_precision_loss)]
        let value = value as f64;
        self.results.push(self.result(subject, metric, value, unit, Kind::Counter, conditions));
    }

    /// Record a measured quantity that is not a time and not exact: a
    /// share or a memory size.
    pub(crate) fn gauge(
        &mut self,
        subject: &dyn Subject,
        metric: &str,
        value: f64,
        unit: &str,
        conditions: &[(&'static str, String)],
    ) {
        let value = rounded(value, 4);
        self.results.push(self.result(subject, metric, value, unit, Kind::Counter, conditions));
    }

    /// Record what the counters `names` grew by between two readings.
    /// A counter either reading lacks is not recorded: it has no value.
    pub(crate) fn growth(
        &mut self,
        subject: &dyn Subject,
        before: Option<&CounterReading>,
        after: Option<&CounterReading>,
        names: &[&str],
        conditions: &[(&'static str, String)],
    ) {
        let (Some(before), Some(after)) = (before, after) else { return };
        for name in names {
            if let Some(grown) = after.since(before, name) {
                self.counter(subject, name, grown, "count", conditions);
            }
        }
    }

    /// Record a latency from its samples, in milliseconds. The plain
    /// control's median is kept under `control`; every other arm's
    /// result carries the median kept under that key.
    pub(crate) fn latency(
        &mut self,
        subject: &dyn Subject,
        metric: &str,
        samples_ms: &[f64],
        control: &str,
        cold: &[&str],
        conditions: &[(&'static str, String)],
    ) -> Option<f64> {
        let exact = measure::percentiles(samples_ms)?;
        let percentiles = Percentiles {
            samples: exact.samples,
            p50: rounded(exact.p50, 3),
            p99: rounded(exact.p99, 3),
            min: rounded(exact.min, 3),
            max: rounded(exact.max, 3),
        };
        let mut result =
            self.result(subject, metric, percentiles.p50, "ms", Kind::WallClock, conditions);
        result.percentiles = Some(percentiles);
        result.cold = cold.iter().map(|cache| (*cache).to_owned()).collect();
        if subject.arm() == Arm::PlainExt4 {
            self.controls.insert(control.to_owned(), percentiles.p50);
        } else {
            result.control = self.controls.get(control).copied();
        }
        self.results.push(result);
        Some(percentiles.p50)
    }

    /// Record the ratio of a median to the plain control's median kept
    /// under `control`. Nothing is recorded for the plain arm itself or
    /// without that control.
    pub(crate) fn ratio(
        &mut self,
        subject: &dyn Subject,
        metric: &str,
        median_ms: Option<f64>,
        control: &str,
        conditions: &[(&'static str, String)],
    ) {
        let denominator = self.controls.get(control).copied().filter(|value| *value > 0.0);
        let (Some(median), Some(denominator)) = (median_ms, denominator) else { return };
        if subject.arm() == Arm::PlainExt4 {
            return;
        }
        let ratio = rounded(median / denominator, 4);
        let mut result = self.result(subject, metric, ratio, "ratio", Kind::WallClock, conditions);
        result.control = Some(denominator);
        self.results.push(result);
    }

    /// Note something about this workload on a subject.
    fn note(&mut self, subject: &dyn Subject, what: &str) {
        self.notes.push(format!("{} on {}: {what}", self.workload, subject.label()));
    }

    /// Note that the workload does not run on a subject, and why.
    pub(crate) fn skip(&mut self, subject: &dyn Subject, why: &str) {
        self.note(subject, &format!("skipped, {why}"));
    }

    fn finish(self) -> Report {
        let quiet = self.machine.load1 <= LOAD_CEILING;
        let mut report = Report { notes: self.notes, ..Report::default() };
        for mut result in self.results {
            if result.kind == Kind::WallClock && !quiet && self.rig.indicative {
                result.indication = true;
            }
            match result.validate() {
                Ok(()) => report.results.push(result),
                Err(error) => report.refused.push(error),
            }
        }
        report
    }
}

/// The worktrees a workload made on one subject. Whatever is still live
/// when the scope ends is removed, also when the workload failed
/// (R-TEST-HERMETIC-AND-CLEAN).
#[derive(Debug)]
pub(crate) struct Scope<'a> {
    rig: &'a Rig,
    subject: &'a dyn Subject,
    live: Vec<crate::subject::Worktree>,
}

impl<'a> Scope<'a> {
    pub(crate) fn new(rig: &'a Rig, subject: &'a dyn Subject) -> Scope<'a> {
        Scope { rig, subject, live: Vec::new() }
    }

    /// Make one worktree.
    pub(crate) fn create(&mut self, commit: &str) -> Result<Created, BenchError> {
        let created = self.subject.create(commit, &self.rig.name())?;
        self.live.push(created.worktree.clone());
        Ok(created)
    }

    /// Make one worktree with the system calls of its creation counted.
    pub(crate) fn create_traced(
        &mut self,
        commit: &str,
    ) -> Result<(Created, SyscallCounts), BenchError> {
        let (created, counts) =
            self.subject.create_traced(commit, &self.rig.name(), &self.rig.strace())?;
        self.live.push(created.worktree.clone());
        Ok((created, counts))
    }

    /// Make `count` worktrees at once: every request leaves at the same
    /// moment.
    pub(crate) fn create_many(
        &mut self,
        commit: &str,
        count: u32,
    ) -> Result<Vec<Created>, BenchError> {
        let names: Vec<String> = (0..count).map(|_| self.rig.name()).collect();
        let start = std::sync::Barrier::new(names.len());
        let subject = self.subject;
        let outcomes: Vec<Result<Created, BenchError>> = std::thread::scope(|scope| {
            let threads: Vec<_> = names
                .iter()
                .map(|name| {
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        subject.create(commit, name)
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| {
                    thread.join().unwrap_or_else(|_| {
                        Err(BenchError::Subject {
                            subject: subject.label().to_owned(),
                            step: "create",
                            detail: "a creation thread panicked".into(),
                        })
                    })
                })
                .collect()
        });
        let mut made = Vec::new();
        let mut failure = None;
        for outcome in outcomes {
            match outcome {
                Ok(created) => {
                    self.live.push(created.worktree.clone());
                    made.push(created);
                }
                Err(error) => failure = failure.or(Some(error)),
            }
        }
        failure.map_or(Ok(made), Err)
    }

    /// Remove one worktree of this scope. Returns request until reply.
    pub(crate) fn remove(&mut self, name: &str) -> Result<Duration, BenchError> {
        let Some(at) = self.live.iter().position(|worktree| worktree.name == name) else {
            return Err(BenchError::Invalid(format!("no worktree {name} in this scope")));
        };
        let worktree = self.live.remove(at);
        self.subject.remove(&worktree)
    }

    /// Remove every worktree of this scope.
    pub(crate) fn clear(&mut self) -> Result<(), BenchError> {
        while let Some(worktree) = self.live.pop() {
            self.subject.remove(&worktree)?;
        }
        Ok(())
    }
}

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        for worktree in self.live.drain(..).rev() {
            // The workload already failed or is done: nothing to add.
            let _ = self.subject.remove(&worktree);
        }
    }
}

/// An I/O failure on a path, as the harness reports it.
pub(crate) fn io(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> BenchError {
    let path = path.display().to_string();
    move |source| BenchError::Io { op, path, source }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_values_are_rounded_to_what_the_clock_resolves() {
        assert_eq!(rounded(500.825_501_000_000_03, 3), 500.826);
        assert_eq!(rounded(0.905_026_201_9, 4), 0.905);
        assert_eq!(rounded(12.0, 3), 12.0);
    }

    #[test]
    fn the_table_has_every_id_once() {
        let listed: Vec<&str> = TABLE.iter().map(|(id, _)| *id).collect();
        assert_eq!(listed, ids::ALL);
    }
}
