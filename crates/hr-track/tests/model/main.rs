//! The executable model of change tracking, and the tests that check
//! `hr_track::rules::answer` against it
//! (R-TEST-MODEL-THE-RISKY-PROTOCOLS, INV-NO-BLINDNESS,
//! INV-UNTRACKED-CACHE).
//!
//! - `world`: a snapshot, a plain twin and an overlay upper kept in step
//!   by the rules of overlayfs, with a clock whose ticks can be coarse
//!   and whose realtime can step;
//! - `git`: what stock git 2.53 trusts and invalidates for a hook
//!   answer, with the untracked cache in both modes, beside a twin that
//!   has no monitor and no cache;
//! - `agent`: the hook's side, which calls the rules under test;
//! - `sim`: one step at a time, the twin compared after every command;
//! - `directed`: the 18 sequences of the git refutation;
//! - `random`: property tests from a fixed seed;
//! - `mutants`: one broken rule at a time, each caught.

// Test helpers outside `#[test]` functions may unwrap too: any failure
// here is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod agent;
mod directed;
mod git;
mod mutants;
mod random;
mod sim;
mod world;
