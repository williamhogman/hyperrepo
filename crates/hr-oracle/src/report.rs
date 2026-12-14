//! Turning a run into something to act on: a summary, a replay file and a
//! shrunk replay file.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::coverage::Coverage;
use crate::error::Result;
use crate::generator::Profile;
use crate::ops::Op;
use crate::replay::ReplayFile;
use crate::runner::{
    Divergence, KeptTwins, Plan, Progress, RunConfig, RunResult, StepTrace, run_with_progress,
};
use crate::shrink::{ShrinkOutcome, shrink};
use crate::trace2::{Trace2Summary, Trace2Totals};

/// A run plus what to do when it diverges.
#[derive(Debug, Clone)]
pub struct Session {
    pub cfg: RunConfig,
    /// Where replay files go.
    pub report_dir: PathBuf,
    /// File name stem for replay files.
    pub name: String,
    /// Budget for shrinking, in twin pairs created. 0 disables shrinking.
    pub shrink_runs: usize,
    /// Write the operations of the run to this replay file whether or not it
    /// diverged, so that a passing run can be replayed too.
    pub record: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShrunkSummary {
    pub operations: usize,
    pub original_operations: usize,
    pub runs: usize,
    pub budget_exhausted: bool,
    /// The divergence the shrunk sequence produces.
    pub divergence: Divergence,
    pub ops: Vec<Op>,
}

/// The machine-readable result of a command. `--json` prints exactly this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Summary {
    /// `ok` or `divergence`.
    pub status: &'static str,
    pub subject: String,
    pub seed: Option<u64>,
    pub profile: Option<&'static str>,
    /// Operations applied.
    pub steps_run: usize,
    /// Full observations compared, the one before any operation included.
    /// With `--observe-every` above 1 this is less than the steps run.
    pub full_observations: u64,
    /// Operation outcomes compared: one per step.
    pub outcome_comparisons: u64,
    pub divergence: Option<Divergence>,
    pub replay_file: Option<PathBuf>,
    pub shrunk_file: Option<PathBuf>,
    pub shrunk: Option<ShrunkSummary>,
    /// Where the twins were left, when asked to keep them on a divergence.
    pub kept_twins: Option<KeptTwins>,
    /// Operation kinds applied, how often each failed in the reference and
    /// why, and how history operations ended.
    pub coverage: Coverage,
    /// Sum of the subject's trace2 counters over the run, when captured.
    pub trace2_total: Option<Trace2Totals>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub trace2_steps: Vec<StepTrace>,
}

impl Summary {
    #[must_use]
    pub fn from_result(
        cfg: &RunConfig,
        result: &RunResult,
        seed: Option<u64>,
        profile: Option<Profile>,
    ) -> Self {
        let trace2_total = (!result.trace.is_empty()).then(|| {
            let mut total = Trace2Summary::default();
            for step in &result.trace {
                total.absorb(&step.operation);
                if let Some(observation) = &step.observation {
                    total.absorb(observation);
                }
            }
            total.totals()
        });
        Self {
            status: if result.divergence.is_some() { "divergence" } else { "ok" },
            subject: cfg.subject.label(),
            seed,
            profile: profile.map(Profile::name),
            steps_run: result.ops.len(),
            full_observations: result.full_observations,
            outcome_comparisons: result.outcome_comparisons,
            divergence: result.divergence.clone(),
            replay_file: None,
            shrunk_file: None,
            shrunk: None,
            kept_twins: result.kept.clone(),
            coverage: result.coverage.clone(),
            trace2_total,
            trace2_steps: result.trace.clone(),
        }
    }

    /// The summary of a shrink command: there was no run of its own to
    /// count, only the shrunk sequence, if the recording still diverges.
    #[must_use]
    pub fn for_shrink(
        cfg: &RunConfig,
        replay: &ReplayFile,
        input: PathBuf,
        shrunk: Option<(ShrunkSummary, PathBuf)>,
    ) -> Self {
        let (shrunk, shrunk_file) = shrunk.unzip();
        Self {
            status: if shrunk.is_some() { "divergence" } else { "ok" },
            subject: cfg.subject.label(),
            seed: replay.seed,
            profile: None,
            steps_run: replay.ops.len(),
            full_observations: 0,
            outcome_comparisons: 0,
            divergence: shrunk.as_ref().map(|s: &ShrunkSummary| s.divergence.clone()),
            replay_file: Some(input),
            shrunk_file,
            shrunk,
            kept_twins: None,
            coverage: Coverage::default(),
            trace2_total: None,
            trace2_steps: Vec::new(),
        }
    }

    #[must_use]
    pub fn diverged(&self) -> bool {
        self.divergence.is_some()
    }

    /// The report for humans.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        let seed = self.seed.map_or_else(String::new, |s| format!(" seed={s}"));
        match &self.divergence {
            None => {
                out.push_str(&format!(
                    "OK{seed} subject={}: no divergence after {} operations, \
                     {} full observations and {} operation outcomes compared\n",
                    self.subject, self.steps_run, self.full_observations, self.outcome_comparisons
                ));
            }
            Some(d) => {
                out.push_str(&format!(
                    "DIVERGENCE{seed} subject={} step={}\n",
                    self.subject, d.step
                ));
                match &d.op {
                    Some(op) => out.push_str(&format!("operation: {}\n", op.describe())),
                    None => {
                        out.push_str("operation: none (the twins differ before any operation)\n");
                    }
                }
                out.push_str(&format!("first differing observation: {}\n{}", d.record, d.detail));
                if !d.also.is_empty() {
                    out.push_str(&format!("also differing: {}\n", d.also.join(", ")));
                }
            }
        }
        if let Some(path) = &self.replay_file {
            out.push_str(&format!("replay file: {}\n", path.display()));
        }
        if let Some(kept) = &self.kept_twins {
            out.push_str(&format!(
                "twins kept for inspection:\n  reference: {}\n  subject:   {}\n",
                kept.reference.display(),
                kept.subject.display()
            ));
        }
        if let Some(shrunk) = &self.shrunk {
            out.push_str(&format!(
                "shrunk from {} to {} operations in {} runs{}\n",
                shrunk.original_operations,
                shrunk.operations,
                shrunk.runs,
                if shrunk.budget_exhausted {
                    " (budget exhausted, may not be minimal)"
                } else {
                    ""
                }
            ));
            for (i, op) in shrunk.ops.iter().enumerate() {
                out.push_str(&format!("  {}. {}\n", i + 1, op.describe()));
            }
            out.push_str(&format!(
                "shrunk sequence diverges at step {} in: {}\n{}",
                shrunk.divergence.step, shrunk.divergence.record, shrunk.divergence.detail
            ));
        }
        if let Some(path) = &self.shrunk_file {
            out.push_str(&format!("shrunk replay file: {}\n", path.display()));
        }
        out
    }
}

fn shrunk_summary(outcome: &ShrinkOutcome) -> Option<ShrunkSummary> {
    outcome.divergence.as_ref().map(|divergence| ShrunkSummary {
        operations: outcome.ops.len(),
        original_operations: outcome.original_len,
        runs: outcome.runs,
        budget_exhausted: outcome.budget_exhausted,
        divergence: divergence.clone(),
        ops: outcome.ops.clone(),
    })
}

/// Shrink a diverging sequence and write the result next to the replay file.
/// Returns `None` when the sequence does not diverge on replay.
pub fn shrink_to_file(
    cfg: &RunConfig,
    ops: &[Op],
    max_runs: usize,
    out: &Path,
    template: &ReplayFile,
    progress: &mut dyn FnMut(Progress),
) -> Result<Option<ShrunkSummary>> {
    let outcome = shrink(cfg, ops, max_runs, progress)?;
    let Some(summary) = shrunk_summary(&outcome) else {
        return Ok(None);
    };
    let mut file = template.clone();
    file.ops = outcome.ops;
    file.divergence = outcome.divergence;
    file.shrunk_from = Some(outcome.original_len);
    file.save(out)?;
    Ok(Some(summary))
}

/// Run a plan. On divergence write the replay file, shrink, and write the
/// shrunk replay file.
pub fn run_session(
    session: &Session,
    plan: Plan<'_>,
    progress: &mut dyn FnMut(Progress),
) -> Result<Summary> {
    let cfg = &session.cfg;
    let (seed, profile) = match plan {
        Plan::Generate { seed, profile, .. } => (Some(seed), Some(profile)),
        Plan::Replay(_) => (None, None),
    };
    let result = run_with_progress(cfg, plan, progress)?;
    let mut summary = Summary::from_result(cfg, &result, seed, profile);
    let mut replay = ReplayFile::new(cfg, result.ops.clone(), result.divergence.clone());
    replay.seed = seed;
    replay.profile = profile.map(|p| p.name().to_owned());
    if let Some(path) = &session.record {
        replay.save(path)?;
    }
    if result.divergence.is_none() {
        return Ok(summary);
    }

    let replay_path = session.report_dir.join(format!("{}.replay.json", session.name));
    replay.save(&replay_path)?;
    summary.replay_file = Some(replay_path);

    // Shrinking makes fresh twins in the work directory, where kept twins
    // are in the way.
    if session.shrink_runs > 0 && result.kept.is_none() {
        let shrunk_path = session.report_dir.join(format!("{}.shrunk.json", session.name));
        let shrunk =
            shrink_to_file(cfg, &result.ops, session.shrink_runs, &shrunk_path, &replay, progress)?;
        if shrunk.is_some() {
            summary.shrunk_file = Some(shrunk_path);
        }
        summary.shrunk = shrunk;
    }
    Ok(summary)
}
