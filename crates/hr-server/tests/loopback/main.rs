//! The server on loopback, against fixture repositories.
//!
//! Every test makes its own upstream (a seeded fixture, so commit ids
//! are the same on every machine), its own server state and its own
//! listener on a free port, and removes them when it ends. The model of
//! what the server must send is stock git: `ls-tree` for closures,
//! `cat-file` for content.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod binary;
mod bounds;
mod calls;
mod closure;
mod ingest;
mod lease;
mod round3;
mod segments;
mod support;
mod watch;
