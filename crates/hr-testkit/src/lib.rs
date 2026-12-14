//! hr-testkit: shared test support.
//!
//! A dev-dependency of the product crates; nothing in a product binary
//! links it. It holds what more than one crate's tests need, so that
//! "hermetic" has one implementation (R-TEST-HERMETIC-AND-CLEAN,
//! R-TEST-DETERMINISTIC):
//!
//! - the hermetic git environment, the seeded fixture generator and the
//!   temporary directory, re-exported from `hr-oracle`;
//! - [`privilege`]: what the machine allows a test to do;
//! - [`mounts`]: a mount table snapshot for leak checks and a guard that
//!   unmounts when a test ends, also when it fails.
//!
//! It depends on `hr-oracle` and on nothing else, so that using it costs
//! a crate's tests no large dependency. Test support that needs a
//! product crate lives in that crate's `tests/support` (the fixture
//! server of `hr-fetch`).
//!
//! Beside the library, this crate is the home of three things that
//! belong to no single product crate:
//!
//! - `oracle/hyperrepo.toml` and `oracle/hr-oracle-stack`: the provider
//!   that lets the differential oracle drive a real hyperrepo worktree;
//! - `walls.toml` and `tests/walls.rs`: the dependency walls of the
//!   workspace as data, checked against `cargo metadata`
//!   (R-ENG-DEPENDENCY-WALLS);
//! - `tests/write_sites.rs`: the lint over write sites to git state
//!   (INV-GIT-OWNS-STATE).
//!
//! Which tests need what is in each crate's README; the summary is in
//! `docs/design/02-crates-and-interfaces.md`, section 13.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod mounts;
pub mod privilege;

use std::path::Path;

pub use hr_oracle::fixture::{FixtureConfig, FixtureInfo, generate as generate_fixture};
pub use hr_oracle::gitenv::GitEnv;
pub use hr_oracle::tmp::TempDir;

/// Assert that a directory tree holds no file: a test's last line for
/// "nothing leaked into the working directory".
pub fn assert_no_files(dir: &Path) {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            assert!(path.is_dir(), "unexpected file {}", path.display());
            pending.push(path);
        }
    }
}
