//! `bench/budgets.toml` and the gate.
//!
//! `bench/budgets.toml` is the performance contract and the single home
//! of budget ids and thresholds (`docs/rules/docs.md`, R-DOC-ONE-HOME).
//! This module reads it and never restates a number from it.
//!
//! One table per budget. The fields the file defines:
//!
//! | Field | Required | Meaning |
//! | --- | --- | --- |
//! | `metric` | yes | what is measured, in words |
//! | `threshold` | yes | the limit, in words |
//! | `workload` | yes | what runs, in words |
//! | `tier` | yes | `every-change`, `on-demand` or `milestone` |
//! | `state` | yes | `target`, `measured` or `enforced` |
//! | `basis` | yes | where the threshold comes from |
//! | `percentile`, `unit`, `baseline`, `control`, `decided_by` | no | as the file's header says |
//! | `gate` | once enforced | the command that gates it |
//!
//! A gate cannot compare a result with a threshold written in words. This
//! reader therefore also accepts, per budget, machine-readable checks:
//!
//! ```toml
//! [[budget.B-EXAMPLE.check]]
//! metric = "snapfs.roundtrips"   # a counter name or a result metric
//! workload = "rg-warm"           # a workload id (hr_bench::workload::ids)
//! max = 0                        # and, or: p50 = ..., p99 = ...
//! ```
//!
//! The file has no `check` table today: adding them is a change to the
//! protected set, made by the file's owners, and keeps the numbers in
//! their one home. Until a budget has checks its verdict is
//! [`Verdict::Unchecked`] and it cannot be enforced.
//!
//! Rules checked by [`Budgets::parse`]: an id starts with `B-`; an
//! enforced budget names its gate and has at least one check; a check
//! has a limit; a check of an every-change budget is a counter (`max`,
//! no percentile; R-PERF-COUNTERS-GATE-TIME-INFORMS).
//!
//! The gate: an `enforced` budget fails the change when a result exceeds
//! a check or a check has no result (a counter the product does not
//! export fails its budget). A `target` or `measured` budget is reported
//! and never fails a change (R-DOC-CITE-OR-MARK). Only results of the
//! hyperrepo arm are judged, and a result labelled an indication is not
//! a result.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::BenchError;
use crate::result::{Arm, BenchResult};

/// When a budget runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tier {
    /// On every change: deterministic counters.
    EveryChange,
    /// On demand, on the reference machine, with a control arm.
    OnDemand,
    /// At a milestone gate: the full workload.
    Milestone,
}

/// How far a budget has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    /// An ambition; nothing measured it on hyperrepo code.
    Target,
    /// Measured on the product, not yet gating.
    Measured,
    /// Gating.
    Enforced,
}

/// One machine-readable limit of a budget.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    /// The metric a result must carry: a counter name
    /// (`hr_common::Counter::name`, or `snapfs.roundtrips`) or a
    /// wall-clock metric the workload defines.
    pub metric: String,
    /// The workload id a result must carry.
    pub workload: String,
    /// The value may not exceed this.
    #[serde(default)]
    pub max: Option<f64>,
    /// The median may not exceed this.
    #[serde(default)]
    pub p50: Option<f64>,
    /// The 99th percentile may not exceed this.
    #[serde(default)]
    pub p99: Option<f64>,
}

/// One budget, as the file states it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// What is measured, in words.
    pub metric: String,
    /// The limit, in words.
    pub threshold: String,
    /// What runs, in words.
    pub workload: String,
    /// When it runs.
    pub tier: Tier,
    /// How far it has come.
    pub state: State,
    /// Where the threshold comes from.
    pub basis: String,
    /// Which statistic the threshold bounds.
    #[serde(default)]
    pub percentile: Option<String>,
    /// The unit of the threshold.
    #[serde(default)]
    pub unit: Option<String>,
    /// The measured status quo, with its source.
    #[serde(default)]
    pub baseline: Option<String>,
    /// The control arm reported with every result.
    #[serde(default)]
    pub control: Option<String>,
    /// The ADR whose decision this budget defends.
    #[serde(default)]
    pub decided_by: Option<String>,
    /// The command that gates it; required once enforced.
    #[serde(default)]
    pub gate: Option<String>,
    /// Machine-readable limits. Empty until the file's owners add them.
    #[serde(default)]
    pub check: Vec<Check>,
}

/// The outcome of one budget.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Every check holds.
    Met,
    /// A check is exceeded.
    Exceeded {
        /// The check's metric.
        metric: String,
        /// Which limit: `max`, `p50` or `p99`.
        limit: &'static str,
        /// The limit's value.
        allowed: f64,
        /// The measured value.
        measured: f64,
    },
    /// No result carries the metric and workload of a check.
    Missing {
        /// The check's metric.
        metric: String,
    },
    /// The budget has no machine-readable check yet.
    Unchecked,
}

impl Check {
    /// Compare one result with this check's limits. `None`: it holds.
    #[must_use]
    pub fn exceeded_by(&self, result: &BenchResult) -> Option<Verdict> {
        let exceeded = |limit, allowed: f64, measured: f64| {
            (measured > allowed).then(|| Verdict::Exceeded {
                metric: self.metric.clone(),
                limit,
                allowed,
                measured,
            })
        };
        let percentiles = result.percentiles;
        self.max
            .and_then(|allowed| exceeded("max", allowed, result.value))
            .or_else(|| {
                self.p50.and_then(|allowed| {
                    exceeded("p50", allowed, percentiles.map_or(result.value, |p| p.p50))
                })
            })
            .or_else(|| {
                self.p99.and_then(|allowed| {
                    // A latency without percentiles cannot show its p99.
                    exceeded("p99", allowed, percentiles.map_or(f64::INFINITY, |p| p.p99))
                })
            })
    }
}

impl Budget {
    /// Judge this budget against results of the hyperrepo arm. The first
    /// check that is exceeded or has no result decides.
    #[must_use]
    pub fn judge(&self, results: &[BenchResult]) -> Verdict {
        if self.check.is_empty() {
            return Verdict::Unchecked;
        }
        for check in &self.check {
            // An indication (a wall-clock number from a loaded machine)
            // is not a result: it can neither meet nor exceed a budget.
            let mut matching = results.iter().filter(|result| {
                result.arm == Arm::Hyperrepo
                    && !result.indication
                    && result.metric == check.metric
                    && result.workload == check.workload
            });
            let Some(first) = matching.next() else {
                return Verdict::Missing { metric: check.metric.clone() };
            };
            // Every matching result must hold: the worst one decides.
            let worst =
                std::iter::once(first).chain(matching).find_map(|result| check.exceeded_by(result));
            if let Some(verdict) = worst {
                return verdict;
            }
        }
        Verdict::Met
    }

    /// Whether an outcome of this budget fails a change.
    #[must_use]
    pub fn fails(&self, verdict: &Verdict) -> bool {
        self.state == State::Enforced && *verdict != Verdict::Met
    }
}

/// Every budget, by id.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budgets {
    /// The budgets.
    pub budget: BTreeMap<String, Budget>,
}

impl Budgets {
    /// Parse `budgets.toml` and check the rules of the file.
    pub fn parse(text: &str) -> Result<Budgets, BenchError> {
        let budgets: Budgets =
            toml::from_str(text).map_err(|error| BenchError::Budgets(error.to_string()))?;
        for (id, budget) in &budgets.budget {
            let bad = |rule: &str| Err(BenchError::Budgets(format!("{id}: {rule}")));
            if !id.starts_with("B-") {
                return bad("a budget id starts with B-");
            }
            if budget.state == State::Enforced {
                if budget.gate.as_deref().is_none_or(str::is_empty) {
                    return bad("an enforced budget names its gate");
                }
                if budget.check.is_empty() {
                    return bad("an enforced budget needs a machine-readable check");
                }
            }
            for check in &budget.check {
                if check.max.is_none() && check.p50.is_none() && check.p99.is_none() {
                    return bad("a check needs max, p50 or p99");
                }
                if budget.tier == Tier::EveryChange && (check.p50.is_some() || check.p99.is_some())
                {
                    return bad(
                        "a check of an every-change budget is a counter: max, no percentile",
                    );
                }
            }
        }
        Ok(budgets)
    }

    /// Judge every budget of one tier. Returns the verdict per budget id,
    /// and whether the change fails.
    #[must_use]
    pub fn gate(&self, tier: Tier, results: &[BenchResult]) -> (BTreeMap<String, Verdict>, bool) {
        let mut verdicts = BTreeMap::new();
        let mut failed = false;
        for (id, budget) in self.budget.iter().filter(|(_, budget)| budget.tier == tier) {
            let verdict = budget.judge(results);
            failed |= budget.fails(&verdict);
            verdicts.insert(id.clone(), verdict);
        }
        (verdicts, failed)
    }
}
