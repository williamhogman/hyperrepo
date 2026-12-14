//! One measurement and the rules it must meet.
//!
//! Every benchmark in the workspace prints
//! `RESULT <metric> <value> <unit> <conditions>` lines; the harness also
//! writes each result as one JSON object. The rules of
//! `docs/rules/performance.md` are enforced here, where a result is
//! recorded, so that no benchmark can forget them:
//!
//! - a wall-clock result on any arm but the plain control carries the
//!   plain control's value from the same run
//!   (R-PERF-ALWAYS-A-CONTROL-ARM);
//! - a latency result carries its sample count, p50 and p99, and says
//!   which caches were cold (R-PERF-PERCENTILES-AND-COLD-WARM);
//! - a wall-clock result taken above the load ceiling is refused, unless
//!   it is labelled an indication; an indication is printed and stored
//!   with its label and is never read by the gate
//!   (R-PERF-QUIET-MACHINE-FOR-TIME);
//! - every result names the commit, the machine, the workload and the
//!   command (R-PERF-MEASURE-BEFORE-CLAIM).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::BenchError;

/// The highest one-minute load average at which a wall-clock result is
/// recorded: the ceiling the performance north star states
/// (`docs/north-star/03-performance.md`, "Quiet machine"), which is the
/// one `spikes/quiet-remeasure/quiet.sh` waited for.
pub const LOAD_CEILING: f64 = 0.5;

/// Which substrate a measurement ran on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arm {
    /// A hyperrepo worktree.
    Hyperrepo,
    /// The control: a plain stock checkout on ext4.
    PlainExt4,
    /// The second control: a btrfs snapshot worktree
    /// (snapshot-baseline spike).
    BtrfsSnapshot,
}

/// What kind of number a result is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A deterministic count: requests, system calls, bytes.
    Counter,
    /// Wall-clock time or a ratio of times.
    WallClock,
}

/// The machine a result was taken on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Machine {
    /// The host name.
    pub host: String,
    /// The kernel release.
    pub kernel: String,
    /// Online CPUs.
    pub cpus: u32,
    /// The one-minute load average when the run started.
    pub load1: f64,
}

/// A latency distribution.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Percentiles {
    /// Number of samples.
    pub samples: u64,
    /// The median.
    pub p50: f64,
    /// The 99th percentile.
    pub p99: f64,
    /// The smallest sample.
    pub min: f64,
    /// The largest sample.
    pub max: f64,
}

/// One measurement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchResult {
    /// The metric: a budget's `metric`, or a free name for a result no
    /// budget reads.
    pub metric: String,
    /// The value: the count, or the p50 for a latency.
    pub value: f64,
    /// The unit: `count`, `bytes`, `ms`, `ratio`.
    pub unit: String,
    /// Counter or wall clock.
    pub kind: Kind,
    /// The substrate.
    pub arm: Arm,
    /// The workload's id ([`crate::workload::ids`]).
    pub workload: String,
    /// The distribution, for a latency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percentiles: Option<Percentiles>,
    /// The same workload on the plain ext4 control, from the same run,
    /// in the unit of `value`. For a result whose unit is `ratio` it is
    /// the denominator, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<f64>,
    /// True for a wall-clock number taken on a machine that was not
    /// quiet: an indication, never evidence for a budget.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub indication: bool,
    /// Which caches were dropped before the run: any of `page`,
    /// `dentry`, `store`, `server`. Empty means warm.
    #[serde(default)]
    pub cold: Vec<String>,
    /// Free conditions: tree size, thread count, worktree count.
    #[serde(default)]
    pub conditions: BTreeMap<String, String>,
    /// The hyperrepo commit that was measured.
    pub commit: String,
    /// The machine.
    pub machine: Machine,
    /// The command that reruns this measurement.
    pub command: String,
    /// When, as an RFC 3339 date and time.
    pub date: String,
}

impl BenchResult {
    /// The ratio to the control arm, when there is one. A result that
    /// is a ratio already is its own.
    #[must_use]
    pub fn ratio(&self) -> Option<f64> {
        if self.unit == "ratio" {
            return Some(self.value);
        }
        self.control.filter(|control| *control > 0.0).map(|control| self.value / control)
    }

    /// The `RESULT` line: metric, value, unit, then the conditions as
    /// `key=value` in key order, starting with arm, workload and caches.
    /// A wall-clock line also states the load it was taken under, and an
    /// indication says so.
    #[must_use]
    pub fn result_line(&self) -> String {
        let arm = serde_json::to_value(self.arm).ok();
        let arm = arm.as_ref().and_then(|value| value.as_str()).unwrap_or("unknown").to_owned();
        let caches = if self.cold.is_empty() {
            "warm".to_owned()
        } else {
            format!("cold:{}", self.cold.join("+"))
        };
        let mut line = format!(
            "RESULT {} {} {} arm={arm} workload={} caches={caches}",
            self.metric, self.value, self.unit, self.workload
        );
        if let Some(percentiles) = &self.percentiles {
            line.push_str(&format!(" samples={} p99={}", percentiles.samples, percentiles.p99));
        }
        if let Some(control) = self.control {
            line.push_str(&format!(" control={control}"));
        }
        if self.kind == Kind::WallClock {
            line.push_str(&format!(" load1={}", self.machine.load1));
        }
        if self.indication {
            line.push_str(" indication=loaded");
        }
        for (key, value) in &self.conditions {
            line.push_str(&format!(" {key}={value}"));
        }
        line
    }

    /// Check the rules of the module documentation. A result that fails
    /// is not recorded.
    pub fn validate(&self) -> Result<(), BenchError> {
        let refuse = |reason: &str| {
            Err(BenchError::Refused { metric: self.metric.clone(), reason: reason.to_owned() })
        };
        if self.commit.is_empty() || self.command.is_empty() || self.workload.is_empty() {
            return refuse(
                "commit, command and workload are required (R-PERF-MEASURE-BEFORE-CLAIM)",
            );
        }
        if self.kind == Kind::WallClock {
            if self.arm != Arm::PlainExt4 && self.control.is_none() {
                return refuse(
                    "a wall-clock result needs its control arm (R-PERF-ALWAYS-A-CONTROL-ARM)",
                );
            }
            // A load that could not be read is not a quiet machine.
            let quiet = self.machine.load1 <= LOAD_CEILING;
            if !quiet && !self.indication {
                return refuse("the machine was not quiet (R-PERF-QUIET-MACHINE-FOR-TIME)");
            }
            if self.unit == "ms"
                && self.percentiles.is_none_or(|percentiles| percentiles.samples == 0)
            {
                return refuse(
                    "a latency needs samples, p50 and p99 (R-PERF-PERCENTILES-AND-COLD-WARM)",
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn sample() -> BenchResult {
        BenchResult {
            metric: "create.wall_ms".into(),
            value: 2.1,
            unit: "ms".into(),
            kind: Kind::WallClock,
            arm: Arm::Hyperrepo,
            workload: "create-warm".into(),
            percentiles: Some(Percentiles { samples: 200, p50: 2.1, p99: 7.5, min: 1.4, max: 9.0 }),
            control: Some(4800.0),
            indication: false,
            cold: Vec::new(),
            conditions: [("entries".to_owned(), "100000".to_owned())].into(),
            commit: "15d88c7".into(),
            machine: Machine {
                host: "rig".into(),
                kernel: "7.0.0-15".into(),
                cpus: 12,
                load1: 0.4,
            },
            command: "hr-bench run create-warm".into(),
            date: "2026-11-19T00:00:00Z".into(),
        }
    }

    #[test]
    fn the_result_line_has_the_house_form() {
        assert_eq!(
            sample().result_line(),
            "RESULT create.wall_ms 2.1 ms arm=hyperrepo workload=create-warm caches=warm \
             samples=200 p99=7.5 control=4800 load1=0.4 entries=100000"
        );
        let json = serde_json::to_string(&sample()).unwrap();
        assert_eq!(serde_json::from_str::<BenchResult>(&json).unwrap(), sample());
        assert!((sample().ratio().unwrap() - 2.1 / 4800.0).abs() < 1e-12);
    }

    #[test]
    fn results_that_break_a_rule_are_refused() {
        sample().validate().unwrap();
        let no_control = BenchResult { control: None, ..sample() };
        assert!(no_control.validate().is_err());
        let mut loaded = sample();
        loaded.machine.load1 = 34.0;
        assert!(loaded.validate().is_err());
        // The ceiling is the north star's, and a load nobody could read
        // is not a quiet machine.
        let mut edge = sample();
        edge.machine.load1 = LOAD_CEILING;
        edge.validate().unwrap();
        edge.machine.load1 = 0.51;
        assert!(edge.validate().is_err());
        edge.machine.load1 = f64::NAN;
        assert!(edge.validate().is_err());
        // Labelled as an indication it is kept, and says so.
        let indication = BenchResult { indication: true, ..loaded.clone() };
        indication.validate().unwrap();
        assert!(indication.result_line().ends_with("load1=34 indication=loaded entries=100000"));
        // The label does not excuse the other rules.
        assert!(BenchResult { control: None, ..indication.clone() }.validate().is_err());
        // A second control arm states the plain control too; the plain
        // control is its own.
        let btrfs = BenchResult { arm: Arm::BtrfsSnapshot, control: None, ..sample() };
        assert!(btrfs.validate().is_err());
        BenchResult { arm: Arm::PlainExt4, control: None, ..sample() }.validate().unwrap();
        let ratio = BenchResult { unit: "ratio".into(), value: 1.05, ..sample() };
        assert_eq!(ratio.ratio(), Some(1.05));
        let no_samples = BenchResult { percentiles: None, ..sample() };
        assert!(no_samples.validate().is_err());
        let counter = BenchResult {
            kind: Kind::Counter,
            unit: "count".into(),
            control: None,
            percentiles: None,
            ..loaded
        };
        // Counters do not vary with load and need no control arm.
        counter.validate().unwrap();
        let anonymous = BenchResult { commit: String::new(), ..sample() };
        assert!(anonymous.validate().is_err());
    }
}
