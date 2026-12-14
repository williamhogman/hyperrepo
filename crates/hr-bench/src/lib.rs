//! hr-bench: the benchmark harness.
//!
//! - [`result`]: one measurement, its `RESULT` line and JSON forms, and
//!   the rules a result must meet to be recorded;
//! - [`budget`]: the `budgets.toml` reader and the gate;
//! - [`cli`]: the command line of `hr-bench run`;
//! - [`subject`]: what a workload runs against: a control arm or
//!   hyperrepo, each behind one seam;
//! - [`measure`]: percentiles, machine facts, the hermetic git
//!   environment and timed commands;
//! - [`syscalls`]: system call counts from `strace`;
//! - [`workload`]: the reference workloads and the rig they run on.
//!
//! The harness measures; it never reaches into the product. Counters
//! come from `hr stats` and from the event logs, so a counter the
//! product does not export fails its budget
//! (R-ENG-OBSERVABLE-BY-DEFAULT).
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, sections 13
//! and 17.13.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod budget;
pub mod cli;
pub mod measure;
pub mod result;
pub mod subject;
pub mod syscalls;
pub mod workload;

pub use budget::{Budget, Budgets, Verdict};
pub use error::BenchError;
pub use result::{Arm, BenchResult};

mod error {
    use hr_common::error::{Classify, ErrorKind};

    /// A failure of the harness itself. A budget that is not met is not
    /// an error: it is a [`crate::Verdict`].
    #[derive(Debug, thiserror::Error)]
    pub enum BenchError {
        /// `budgets.toml` does not parse or breaks a rule of the file.
        #[error("budgets: {0}")]
        Budgets(String),
        /// A result breaks a rule of the harness and is not recorded.
        #[error("result {metric} refused: {reason}")]
        Refused {
            /// The metric.
            metric: String,
            /// The rule it breaks.
            reason: String,
        },
        /// A file could not be read or written.
        #[error("{op} {path}: {source}")]
        Io {
            /// What was attempted.
            op: &'static str,
            /// The path.
            path: String,
            /// The system error.
            source: std::io::Error,
        },
        /// A subject's command or the agent failed.
        #[error("subject {subject}: {step}: {detail}")]
        Subject {
            /// The subject's label.
            subject: String,
            /// What was asked of it.
            step: &'static str,
            /// What it answered.
            detail: String,
        },
        /// A tool the harness runs (git, rg, find, strace) failed.
        #[error("{tool}: {detail}")]
        Tool {
            /// The program.
            tool: String,
            /// Its exit status and the end of its stderr.
            detail: String,
        },
        /// The workload cannot run on this machine or on this rig.
        #[error("unsupported here: {0}")]
        Unsupported(String),
        /// The harness was asked for something that does not exist.
        #[error("{0}")]
        Invalid(String),
    }

    impl Classify for BenchError {
        fn kind(&self) -> ErrorKind {
            match self {
                BenchError::Budgets(_) | BenchError::Invalid(_) => ErrorKind::Invalid,
                BenchError::Refused { .. } => ErrorKind::Refused,
                BenchError::Io { .. } | BenchError::Subject { .. } | BenchError::Tool { .. } => {
                    ErrorKind::Unavailable
                }
                BenchError::Unsupported(_) => ErrorKind::Unsupported,
            }
        }

        fn code(&self) -> &'static str {
            match self {
                BenchError::Budgets(_) => "bench.budgets",
                BenchError::Refused { .. } => "bench.refused",
                BenchError::Io { .. } => "bench.io",
                BenchError::Subject { .. } => "bench.subject",
                BenchError::Tool { .. } => "bench.tool",
                BenchError::Unsupported(_) => "bench.unsupported",
                BenchError::Invalid(_) => "bench.invalid",
            }
        }
    }
}
