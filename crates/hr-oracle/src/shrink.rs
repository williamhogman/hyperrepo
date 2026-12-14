//! Shrinking a diverging operation list by delta debugging.
//!
//! A divergence after 180 random operations is hard to reason about. The
//! shrinker removes chunks of operations and keeps a removal whenever fresh
//! twins still diverge without the chunk, until no single chunk can go or
//! the effort budget is spent. Any divergence counts: the operations are
//! applied identically to both twins, so every difference is a defect.

use std::collections::HashMap;

use crate::error::Result;
use crate::ops::Op;
use crate::runner::{Divergence, Plan, Progress, RunConfig, run};

#[derive(Debug, Clone)]
pub struct ShrinkOutcome {
    /// The shortest diverging sequence found. Empty when the twins differ
    /// before any operation.
    pub ops: Vec<Op>,
    /// The divergence of `ops`, or `None` when the input did not diverge
    /// when replayed, in which case `ops` is the input unchanged.
    pub divergence: Option<Divergence>,
    pub original_len: usize,
    /// Twin pairs created.
    pub runs: usize,
    /// True when the budget ran out before a minimal sequence was reached.
    pub budget_exhausted: bool,
}

struct Shrinker<'a> {
    cfg: RunConfig,
    max_runs: usize,
    runs: usize,
    /// Results by candidate, so that no sequence is ever run twice.
    seen: HashMap<String, Option<Divergence>>,
    progress: &'a mut dyn FnMut(Progress),
}

impl Shrinker<'_> {
    fn exhausted(&self) -> bool {
        self.runs >= self.max_runs
    }

    /// Does `candidate` diverge? `Ok(None)` when it does not or when the
    /// budget is spent.
    fn test(&mut self, candidate: &[Op]) -> Result<Option<Divergence>> {
        let key = serde_json::to_string(candidate).unwrap_or_default();
        if let Some(known) = self.seen.get(&key) {
            return Ok(known.clone());
        }
        if self.exhausted() {
            return Ok(None);
        }
        self.runs += 1;
        (self.progress)(Progress::Shrink { run: self.runs, operations: candidate.len() });
        let divergence = run(&self.cfg, Plan::Replay(candidate))?.divergence;
        self.seen.insert(key, divergence.clone());
        Ok(divergence)
    }
}

/// Operations after the diverging step never ran; drop them.
fn truncate(ops: &[Op], divergence: &Divergence) -> Vec<Op> {
    let keep = usize::try_from(divergence.step).unwrap_or(usize::MAX).min(ops.len());
    ops[..keep].to_vec()
}

/// Shrink `ops`. `max_runs` bounds the number of twin pairs created.
/// `progress` is called before each run with the run number and the length
/// of the candidate.
pub fn shrink(
    cfg: &RunConfig,
    ops: &[Op],
    max_runs: usize,
    progress: &mut dyn FnMut(Progress),
) -> Result<ShrinkOutcome> {
    let original_len = ops.len();
    // Observe after every step while shrinking, so that a candidate stops at
    // its first difference. If the divergence only shows at the original
    // cadence (an observation can itself change what git does next), keep
    // that cadence instead.
    let mut every_step = cfg.clone();
    every_step.observe_every = 1;
    // Candidates are thrown away; none of them is kept for inspection.
    every_step.keep_twins = false;
    let mut shrinker = Shrinker {
        cfg: every_step,
        max_runs: max_runs.max(1),
        runs: 0,
        seen: HashMap::new(),
        progress,
    };

    let mut first = shrinker.test(ops)?;
    if first.is_none() && cfg.observe_every > 1 {
        shrinker.cfg.observe_every = cfg.observe_every;
        shrinker.seen.clear();
        first = shrinker.test(ops)?;
    }
    let Some(mut divergence) = first else {
        return Ok(ShrinkOutcome {
            ops: ops.to_vec(),
            divergence: None,
            original_len,
            runs: shrinker.runs,
            budget_exhausted: false,
        });
    };
    let mut current = truncate(ops, &divergence);

    // Two cheap guesses that often end the search at once: the twins differ
    // from the start, or the last operation alone is enough.
    if !current.is_empty() {
        if let Some(d) = shrinker.test(&[])? {
            divergence = d;
            current.clear();
        } else if current.len() > 1 {
            let last = vec![current[current.len() - 1].clone()];
            if let Some(d) = shrinker.test(&last)? {
                current = truncate(&last, &d);
                divergence = d;
            }
        }
    }

    // ddmin over complements. The last operation is the one that diverged,
    // and everything before it did not diverge, so removing it can never
    // help: only the operations before it are candidates for removal.
    let mut granularity = 2usize;
    let mut minimal = current.len() < 2;
    while current.len() >= 2 && !shrinker.exhausted() {
        let removable = current.len() - 1;
        let granularity_now = granularity.min(removable);
        let chunk = removable.div_ceil(granularity_now);
        let mut reduced = false;
        let mut start = 0;
        while start < removable && !shrinker.exhausted() {
            let end = (start + chunk).min(removable);
            let mut candidate = current[..start].to_vec();
            candidate.extend_from_slice(&current[end..]);
            if let Some(d) = shrinker.test(&candidate)? {
                current = truncate(&candidate, &d);
                divergence = d;
                granularity = granularity_now.saturating_sub(1).max(2);
                reduced = true;
                break;
            }
            start = end;
        }
        if current.len() < 2 {
            minimal = true;
        } else if !reduced && start >= removable {
            // Every chunk of this size was tried and none could go.
            if chunk == 1 {
                minimal = true;
                break;
            }
            granularity = (granularity_now * 2).min(removable);
        }
    }

    Ok(ShrinkOutcome {
        ops: current,
        divergence: Some(divergence),
        original_len,
        runs: shrinker.runs,
        budget_exhausted: !minimal,
    })
}
