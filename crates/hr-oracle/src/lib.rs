//! hr-oracle: a twin-worktree differential oracle for hyperrepo.
//!
//! Two worktrees of one commit receive the same operations: a REFERENCE
//! twin, which is always a plain stock git checkout, and a SUBJECT twin made
//! by the provider under test. After every step the oracle compares what
//! stock git and plain system calls report in each. Any difference is a
//! defect in the subject. See `README.md` in this crate.

pub mod compare;
pub mod coverage;
pub mod error;
pub mod exec;
pub mod faulty;
pub mod fixture;
pub mod generator;
pub mod gitenv;
mod mmap;
pub mod observe;
pub mod ops;
pub mod provider;
pub mod replay;
pub mod report;
pub mod rng;
pub mod runner;
pub mod shrink;
pub mod state;
pub mod tmp;
pub mod trace2;
pub mod twin;

pub use error::{Error, Result};
