//! The run loop: create the twins, apply operations to both, compare.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::compare::{Difference, first_difference, outcome_difference};
use crate::coverage::Coverage;
use crate::error::{Error, IoContext, Result};
use crate::generator::{Generator, Profile};
use crate::gitenv::{GitEnv, RUN_CLOCK_OFFSET};
use crate::observe::{Depth, Hashing, Look, Observation, ObserveConfig, hex, observe};
use crate::ops::Op;
use crate::provider::{PlainProvider, SubjectSpec};
use crate::state::{History, RefState};
use crate::tmp::remove_tree;
use crate::trace2::Trace2Summary;
use crate::twin::{OpOutcome, Origin, Role, Twin};

/// Which files an observation reads in full.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentPolicy {
    /// Every file, at every observation.
    #[default]
    Full,
    /// Before the last step, only files at paths a file operation named;
    /// every file at the last observation. Reading a file makes a lazy
    /// subject fetch it. With this policy the operations of a run meet
    /// files nobody has read, which is where a lazy subject can go wrong,
    /// and a file with wrong content is still found, at the end.
    Cold,
}

impl ContentPolicy {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Cold => "cold",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Full, Self::Cold].into_iter().find(|p| p.name() == name)
    }
}

/// When an observation asks which index entries have stale stat data,
/// before anything refreshes the index.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexStat {
    /// At every observation.
    #[default]
    Every,
    /// Before the first operation only: the index a provider delivered.
    ///
    /// For subjects that run an fsmonitor. With a monitor on, stock git
    /// does not re-read the stat data of an entry the monitor has not named,
    /// so after `git mv` the moved entry keeps its old ctime in the index
    /// and `git diff-files` lists it until the next refresh, where a git
    /// without monitor lists nothing. That is stock git's own behaviour,
    /// with any monitor, however correct.
    Initial,
    Never,
}

impl IndexStat {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Every => "every",
            Self::Initial => "initial",
            Self::Never => "never",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Every, Self::Initial, Self::Never].into_iter().find(|p| p.name() == name)
    }

    fn asked_at(self, step: u64) -> bool {
        match self {
            Self::Every => true,
            Self::Initial => step == 0,
            Self::Never => false,
        }
    }
}

/// Everything about a run except which operations it applies.
#[derive(Debug, Clone)]
pub struct RunConfig {
    /// The repository both twins are cloned from.
    pub source: PathBuf,
    /// Branch name or commit id both twins start at.
    pub commit: String,
    pub subject: SubjectSpec,
    /// An existing directory the run may fill and empty again. The twins
    /// live in `reference/` and `subject/` below it.
    pub workdir: PathBuf,
    /// Compare full observations after every Nth step. Operation outcomes
    /// are compared after every step regardless.
    pub observe_every: u64,
    pub excluded_roots: Vec<String>,
    pub ignored_ref_prefixes: Vec<String>,
    pub content: ContentPolicy,
    pub index_stat: IndexStat,
    /// Call the provider's settle hook before each observation. Off proves
    /// that a provider does not need the hook to be correct.
    pub settle: bool,
    /// Capture the subject's trace2 events per step.
    pub trace2: bool,
    /// On a divergence, leave both twins where they are instead of removing
    /// them, so that their state can be inspected.
    pub keep_twins: bool,
    /// The git program both twins run. `None` means `git` from `PATH`.
    pub git: Option<PathBuf>,
}

impl RunConfig {
    /// A configuration with the defaults: every step observed, every file
    /// read, the settle hook on.
    #[must_use]
    pub fn new(source: PathBuf, commit: String, subject: SubjectSpec, workdir: PathBuf) -> Self {
        Self {
            source,
            commit,
            subject,
            workdir,
            observe_every: 1,
            excluded_roots: Vec::new(),
            ignored_ref_prefixes: Vec::new(),
            content: ContentPolicy::Full,
            index_stat: IndexStat::Every,
            settle: true,
            trace2: false,
            keep_twins: false,
            git: None,
        }
    }
}

/// Where the operations come from.
#[derive(Debug, Clone, Copy)]
pub enum Plan<'a> {
    Generate { seed: u64, steps: u64, profile: Profile },
    Replay(&'a [Op]),
}

/// The first point at which the twins differed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Divergence {
    /// Step after which the difference was seen. 0 means the twins already
    /// differed before any operation.
    pub step: u64,
    /// The operation applied at that step.
    pub op: Option<Op>,
    /// The first observation that differed.
    pub record: String,
    pub detail: String,
    /// Observations after the first that differed as well.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<String>,
}

impl Divergence {
    /// Whether `record` is among the observations that differed.
    #[must_use]
    pub fn involves(&self, record: &str) -> bool {
        self.record == record || self.also.iter().any(|r| r == record)
    }
}

/// Trace2 counters of the subject for one step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepTrace {
    pub step: u64,
    /// Events from the operation itself.
    pub operation: Trace2Summary,
    /// Events from the observation commands, when the step was observed.
    pub observation: Option<Trace2Summary>,
}

/// Where the twins of a diverged run were left, when asked to keep them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeptTwins {
    pub reference: PathBuf,
    pub subject: PathBuf,
}

#[derive(Debug, Clone)]
pub struct RunResult {
    /// The operations applied, in order, the diverging one included.
    pub ops: Vec<Op>,
    pub divergence: Option<Divergence>,
    /// One digest per step of what the reference twin showed: index 0 is the
    /// state before any operation. Two runs of the same operations must
    /// produce the same list.
    pub digests: Vec<String>,
    /// Full observations compared, the one before any operation included.
    pub full_observations: u64,
    /// Operation outcomes compared: one per step.
    pub outcome_comparisons: u64,
    pub coverage: Coverage,
    pub trace: Vec<StepTrace>,
    pub kept: Option<KeptTwins>,
}

/// What a run reports while it is under way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// `step` of `total` operations were applied and compared.
    Step { step: u64, total: u64 },
    /// Shrinking: run number `run` tries a sequence of `operations`.
    Shrink { run: usize, operations: usize },
}

/// Both twins. Dropping the pair removes them, so that no exit path leaves a
/// worktree (or, for a real provider, a mount) behind.
#[derive(Debug)]
struct TwinPair {
    env: GitEnv,
    reference: Twin,
    subject: Twin,
}

impl TwinPair {
    /// `workdir` and the source must be canonical already.
    fn create(cfg: &RunConfig, source: &Path, workdir: &Path, env: &GitEnv) -> Result<Self> {
        let origin = Origin { source: source.to_path_buf(), commit: cfg.commit.clone() };
        for name in ["reference", "subject"] {
            if workdir.join(name).exists() {
                return Err(Error::Environment(format!(
                    "{} already exists; the work directory must not hold an earlier run",
                    workdir.join(name).display()
                )));
            }
        }
        let subject_provider = cfg.subject.build();
        let (reference, subject) = std::thread::scope(|scope| {
            let reference_origin = origin.clone();
            let reference_home = workdir.join("reference");
            let handle = scope.spawn(move || {
                Twin::create(
                    Role::Reference,
                    Box::new(PlainProvider),
                    env,
                    reference_origin,
                    &reference_home,
                    false,
                )
            });
            let subject = Twin::create(
                Role::Subject,
                subject_provider,
                env,
                origin.clone(),
                &workdir.join("subject"),
                cfg.trace2,
            )
            .map(|twin| twin.with_injector(cfg.subject.injector()));
            let reference = handle.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
            (reference, subject)
        });
        match (reference, subject) {
            (Ok(reference), Ok(subject)) => Ok(Self { env: env.clone(), reference, subject }),
            (Ok(mut twin), Err(err)) | (Err(err), Ok(mut twin)) => {
                let _ = twin.remove(env);
                Err(err)
            }
            (Err(err), Err(_)) => Err(err),
        }
    }

    fn remove(&mut self) -> Result<()> {
        let reference = self.reference.remove(&self.env);
        let subject = self.subject.remove(&self.env);
        subject.and(reference)
    }

    /// Leave both twins where they are.
    fn keep(&mut self) -> KeptTwins {
        self.reference.abandon();
        self.subject.abandon();
        KeptTwins {
            reference: self.reference.worktree.clone(),
            subject: self.subject.worktree.clone(),
        }
    }
}

impl Drop for TwinPair {
    fn drop(&mut self) {
        // Already removed on the normal path; this covers errors and panics.
        let _ = self.remove();
    }
}

/// The pinned git environment of a run, removed on every way out, a failed
/// twin creation included: nothing of a finished run may stay in a work
/// directory the caller owns.
#[derive(Debug)]
struct EnvDir {
    path: PathBuf,
    keep: bool,
}

impl Drop for EnvDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = remove_tree(&self.path);
        }
    }
}

fn hashing(policy: ContentPolicy, touched: &BTreeSet<String>, last: bool) -> Hashing<'_> {
    match policy {
        ContentPolicy::Full => Hashing::All,
        ContentPolicy::Cold if last => Hashing::All,
        ContentPolicy::Cold => Hashing::Only(touched),
    }
}

fn apply_both(pair: &mut TwinPair, step: u64, op: &Op) -> Result<(OpOutcome, OpOutcome)> {
    let TwinPair { env, reference, subject } = pair;
    let env: &GitEnv = env;
    std::thread::scope(|scope| {
        let handle = scope.spawn(move || reference.apply(env, step, op));
        let subject_outcome = subject.apply(env, step, op);
        let reference_outcome = handle.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
        Ok((reference_outcome?, subject_outcome?))
    })
}

fn observe_both(
    pair: &mut TwinPair,
    look: &Look<'_>,
    settle: bool,
    config: &ObserveConfig,
) -> Result<(Observation, Observation)> {
    if settle {
        pair.subject.settle(&pair.env)?;
    }
    let TwinPair { env, reference, subject } = pair;
    let (env, reference, subject): (&GitEnv, &Twin, &Twin) = (env, reference, subject);
    std::thread::scope(|scope| {
        let handle = scope.spawn(move || observe(reference, env, look, config));
        let subject_obs = observe(subject, env, look, config);
        let reference_obs = handle.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
        Ok((reference_obs?, subject_obs?))
    })
}

/// What the generator needs to know about history, asked of the reference
/// twin only, and only when a ref moved: the compared observations do not
/// hold it.
#[derive(Debug, Default)]
struct HistoryCache {
    refs: Vec<u8>,
    history: Option<History>,
}

impl HistoryCache {
    fn lookup(&mut self, pair: &TwinPair, view: &Observation, step: u64) -> Result<History> {
        let refs = view.record("refs").map(|r| r.data.clone()).unwrap_or_default();
        if let Some(history) = &self.history
            && refs == self.refs
        {
            return Ok(history.clone());
        }
        // Read-only, and with optional locks off they cannot touch the
        // index, so asking only the reference does not disturb it.
        let lines = |args: &[&str]| -> Result<Vec<String>> {
            let out = pair.reference.git(&pair.env, step, args, false)?;
            // An unborn HEAD has no history; that is an answer, not an error.
            Ok(if out.ok() {
                out.stdout_text().lines().map(str::to_owned).collect()
            } else {
                Vec::new()
            })
        };
        let history = History {
            recent: lines(&["rev-list", "--max-count=16", "HEAD", "--"])?,
            no_merged: lines(&["branch", "--no-merged", "HEAD", "--format=%(refname:short)"])?,
        };
        self.refs = refs;
        self.history = Some(history.clone());
        Ok(history)
    }
}

/// Where the operations of a run come from.
enum Source<'a> {
    Generated { generator: Box<Generator>, steps: u64, history: HistoryCache },
    Replay(&'a [Op]),
}

impl Source<'_> {
    fn total(&self) -> u64 {
        match self {
            Self::Generated { steps, .. } => *steps,
            Self::Replay(ops) => ops.len() as u64,
        }
    }

    /// Whether the next operation depends on the state of the reference
    /// twin, which then has to be looked at after every step.
    fn needs_view(&self) -> bool {
        matches!(self, Self::Generated { .. })
    }

    fn next(&mut self, step: u64, pair: &TwinPair, view: &Observation) -> Result<Option<Op>> {
        match self {
            Self::Generated { generator, history, .. } => {
                // Only ever the reference twin: see `state`.
                let history = history.lookup(pair, view, step)?;
                let state = RefState::from_observation(view, pair.reference.open_slots(), history);
                Ok(Some(generator.next(&state, step)))
            }
            Self::Replay(ops) => {
                Ok(usize::try_from(step - 1).ok().and_then(|i| ops.get(i)).cloned())
            }
        }
    }
}

fn step_digest(outcome: Option<&OpOutcome>, observation: Option<&Observation>) -> String {
    let mut hasher = Sha256::new();
    if let Some(o) = outcome {
        hasher.update(o.code.to_le_bytes());
        hasher.update((o.stdout.len() as u64).to_le_bytes());
        hasher.update(&o.stdout);
        hasher.update((o.stderr.len() as u64).to_le_bytes());
        hasher.update(&o.stderr);
    }
    if let Some(obs) = observation {
        hasher.update(obs.digest().as_bytes());
    }
    hex(&hasher.finalize())
}

fn divergence(step: u64, op: Option<&Op>, diff: Difference) -> Divergence {
    Divergence { step, op: op.cloned(), record: diff.record, detail: diff.detail, also: diff.also }
}

/// The paths a file operation names, as they resolve in the reference twin:
/// what a cold run reads from then on.
fn touched_paths(op: &Op, reference: &Twin, touched: &mut BTreeSet<String>) {
    let paths: Vec<&String> = match op {
        Op::Create { path, .. }
        | Op::WriteText { path, .. }
        | Op::Overwrite { path, .. }
        | Op::Append { path, .. }
        | Op::Truncate { path, .. }
        | Op::RewriteSameSize { path, .. }
        | Op::Delete { path }
        | Op::Mkdir { path }
        | Op::Rmdir { path }
        | Op::Chmod { path, .. }
        | Op::Symlink { path, .. }
        | Op::RetargetSymlink { path, .. }
        | Op::ReplaceWithSymlink { path, .. }
        | Op::ReplaceWithFile { path, .. }
        | Op::FileToDir { path, .. }
        | Op::DirToFile { path, .. }
        | Op::MmapWrite { path, .. }
        | Op::HandleOpen { path, .. }
        | Op::Touch { path } => vec![path],
        Op::RenameFile { from, to }
        | Op::RenameOver { from, to }
        | Op::RenameDir { from, to }
        | Op::HardLink { src: from, dst: to }
        | Op::CopyPreserve { src: from, dst: to } => vec![from, to],
        // A handle write goes to the file its slot was opened on, which is
        // in the set since then. Git operations and events name no path.
        Op::HandleWrite { .. } | Op::HandleClose { .. } | Op::SubjectEvent { .. } | Op::Git(_) => {
            Vec::new()
        }
    };
    for path in paths {
        touched.insert(reference.resolve_relative(path).unwrap_or_else(|| path.clone()));
    }
}

fn drive(
    cfg: &RunConfig,
    pair: &mut TwinPair,
    plan: Plan<'_>,
    progress: &mut dyn FnMut(Progress),
) -> Result<RunResult> {
    let observe_config = ObserveConfig {
        excluded_roots: cfg.excluded_roots.clone(),
        ignored_ref_prefixes: cfg.ignored_ref_prefixes.clone(),
    };
    let observe_every = cfg.observe_every.max(1);
    let mut source = match plan {
        Plan::Generate { seed, steps, profile } => Source::Generated {
            generator: Box::new(Generator::new(seed, profile).with_events(cfg.subject.events())),
            steps,
            history: HistoryCache::default(),
        },
        Plan::Replay(ops) => Source::Replay(ops),
    };
    let total = source.total();
    let mut result = RunResult {
        ops: Vec::new(),
        divergence: None,
        digests: Vec::new(),
        full_observations: 0,
        outcome_comparisons: 0,
        coverage: Coverage::default(),
        trace: Vec::new(),
        kept: None,
    };
    // Paths a cold run reads: what file operations named so far.
    let mut touched: BTreeSet<String> = BTreeSet::new();

    // The twins must agree before anything is done to them.
    let look = Look {
        step: 0,
        depth: Depth::Full,
        hashing: hashing(cfg.content, &touched, total == 0),
        index_stat: cfg.index_stat.asked_at(0),
    };
    let (mut reference_view, subject_view) =
        observe_both(pair, &look, cfg.settle, &observe_config)?;
    result.full_observations += 1;
    result.digests.push(step_digest(None, Some(&reference_view)));
    if let Some(summary) = pair.subject.take_trace() {
        result.trace.push(StepTrace {
            step: 0,
            operation: Trace2Summary::default(),
            observation: Some(summary),
        });
    }
    if let Some(diff) = first_difference(&reference_view, &subject_view) {
        result.divergence = Some(divergence(0, None, diff));
        return Ok(result);
    }

    for step in 1..=total {
        let Some(op) = source.next(step, pair, &reference_view)? else {
            break;
        };
        result.ops.push(op.clone());
        if cfg.content == ContentPolicy::Cold {
            // Before the operation: afterwards a renamed directory or a
            // replaced symlink would resolve differently.
            touched_paths(&op, &pair.reference, &mut touched);
        }

        let (reference_outcome, subject_outcome) = apply_both(pair, step, &op)?;
        result.coverage.record(&op, &reference_outcome);
        let operation_trace = pair.subject.take_trace();

        result.outcome_comparisons += 1;
        if let Some(diff) = outcome_difference(&reference_outcome, &subject_outcome) {
            result.digests.push(step_digest(Some(&reference_outcome), None));
            result.divergence = Some(divergence(step, Some(&op), diff));
            return Ok(result);
        }

        let observed = step % observe_every == 0 || step == total;
        let mut difference = None;
        if observed {
            let look = Look {
                step,
                depth: Depth::Full,
                hashing: hashing(cfg.content, &touched, step == total),
                index_stat: cfg.index_stat.asked_at(step),
            };
            let (reference_obs, subject_obs) =
                observe_both(pair, &look, cfg.settle, &observe_config)?;
            result.full_observations += 1;
            difference = first_difference(&reference_obs, &subject_obs);
            result.digests.push(step_digest(Some(&reference_outcome), Some(&reference_obs)));
            reference_view = reference_obs;
        } else {
            result.digests.push(step_digest(Some(&reference_outcome), None));
            if source.needs_view() {
                // The generator still needs to know the reference state. A
                // probe takes no lock and writes nothing, so the reference is
                // not disturbed between compared observations.
                reference_view =
                    observe(&pair.reference, &pair.env, &Look::probe(step), &observe_config)?;
            }
        }
        if let Some(operation) = operation_trace {
            let observation = if observed { pair.subject.take_trace() } else { None };
            result.trace.push(StepTrace { step, operation, observation });
        }
        if let Some(diff) = difference {
            result.divergence = Some(divergence(step, Some(&op), diff));
            return Ok(result);
        }
        progress(Progress::Step { step, total });
    }
    Ok(result)
}

/// Run one plan against a fresh pair of twins and remove them afterwards.
pub fn run(cfg: &RunConfig, plan: Plan<'_>) -> Result<RunResult> {
    run_with_progress(cfg, plan, &mut |_| {})
}

/// As [`run`], reporting each finished step to `progress`.
pub fn run_with_progress(
    cfg: &RunConfig,
    plan: Plan<'_>,
    progress: &mut dyn FnMut(Progress),
) -> Result<RunResult> {
    std::fs::create_dir_all(&cfg.workdir).ctx(|| format!("create {}", cfg.workdir.display()))?;
    let workdir = std::fs::canonicalize(&cfg.workdir)
        .ctx(|| format!("canonicalize {}", cfg.workdir.display()))?;
    let source = std::fs::canonicalize(&cfg.source)
        .map_err(|e| Error::Environment(format!("source {}: {e}", cfg.source.display())))?;
    crate::exec::check_filesystem(&workdir)?;
    let mut env_dir = EnvDir { path: workdir.join("env"), keep: false };
    let env = GitEnv::prepare_with(&env_dir.path, &workdir, cfg.git.as_deref())?
        .with_clock_offset(RUN_CLOCK_OFFSET);
    env.require_supported_git(&workdir)?;
    let mut pair = TwinPair::create(cfg, &source, &workdir, &env)?;
    match drive(cfg, &mut pair, plan, progress) {
        Ok(mut result) if cfg.keep_twins && result.divergence.is_some() => {
            result.kept = Some(pair.keep());
            // Git commands run in the kept twins by hand need the pinned
            // configuration too.
            env_dir.keep = true;
            Ok(result)
        }
        outcome => {
            let teardown = pair.remove();
            let result = outcome?;
            teardown?;
            Ok(result)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_policies_have_names() {
        for policy in [ContentPolicy::Full, ContentPolicy::Cold] {
            assert_eq!(ContentPolicy::parse(policy.name()), Some(policy));
        }
        assert_eq!(ContentPolicy::parse("warm"), None);
        assert_eq!(ContentPolicy::default(), ContentPolicy::Full);
        for policy in [IndexStat::Every, IndexStat::Initial, IndexStat::Never] {
            assert_eq!(IndexStat::parse(policy.name()), Some(policy));
        }
        assert!(IndexStat::Every.asked_at(7) && IndexStat::Initial.asked_at(0));
        assert!(!IndexStat::Initial.asked_at(1) && !IndexStat::Never.asked_at(0));
    }

    #[test]
    fn a_divergence_knows_every_record_it_shows_in() {
        let d = Divergence {
            step: 1,
            op: None,
            record: "index-stat".into(),
            detail: String::new(),
            also: vec!["status".into()],
        };
        assert!(d.involves("index-stat") && d.involves("status") && !d.involves("manifest"));
    }
}
