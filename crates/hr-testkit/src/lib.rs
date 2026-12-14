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

use std::path::{Path, PathBuf};

pub use hr_oracle::fixture::{FixtureConfig, FixtureInfo, generate as generate_fixture};
pub use hr_oracle::gitenv::GitEnv;
pub use hr_oracle::tmp::TempDir;

/// A writable directory for a Linux overlay/FUSE test suite's upper
/// layers and state.
///
/// Order of preference:
/// 1. `$HR_TEST_DATA_DIR/<suite>` when set and non-empty;
/// 2. `/var/lib/hyperrepo/<suite>` when `/var/lib/hyperrepo` can be
///    created and written (privileged VM rigs);
/// 3. `/var/tmp/hr-test/<suite>` when `/var/tmp` is writable (persistent
///    local filesystem that supports `user.overlay.*` xattrs in rootless
///    user namespaces);
/// 4. `<temp_dir>/hr-test/<suite>` as a last resort.
#[must_use]
pub fn test_data_dir(suite: &str) -> PathBuf {
    if let Some(root) = std::env::var_os("HR_TEST_DATA_DIR")
        && !root.is_empty()
    {
        return PathBuf::from(root).join(suite);
    }
    let privileged = Path::new("/var/lib/hyperrepo").join(suite);
    if can_use_dir(&privileged) {
        return privileged;
    }
    let var_tmp = Path::new("/var/tmp/hr-test").join(suite);
    if can_use_dir(&var_tmp) {
        return var_tmp;
    }
    std::env::temp_dir().join("hr-test").join(suite)
}

/// A writable mount root for a Linux overlay/FUSE test suite that lives
/// on a different file system from `data_dir` when one is available.
///
/// `Mounter::upper_in_use` requires `run_dir` (`elsewhere`) to be on a
/// different mount from the volume's `upper` directory. On hosts where
/// `/tmp` is `tmpfs`, `/tmp/<name>` is used directly; on hosts where `/tmp`
/// shares the root ext4 partition with `data_dir`, `$XDG_RUNTIME_DIR`,
/// `/dev/shm`, or `/run` (each `tmpfs`) is chosen instead.
#[must_use]
pub fn test_mount_root(name: &str, data_dir: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let data_dev = existing_dev(data_dir);
        let mut candidates: Vec<PathBuf> = vec![PathBuf::from("/tmp")];
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR")
            && !runtime.is_empty()
        {
            candidates.push(PathBuf::from(runtime));
        }
        candidates.push(PathBuf::from("/dev/shm"));
        candidates.push(PathBuf::from("/run"));
        if let Some(dev) = data_dev {
            for base in &candidates {
                if let Ok(meta) = std::fs::metadata(base)
                    && meta.dev() != dev
                {
                    let candidate = base.join(name);
                    if can_use_dir(&candidate) {
                        let _ = std::fs::remove_dir(&candidate);
                        return candidate;
                    }
                }
            }
        }
    }
    let _ = data_dir;
    PathBuf::from("/tmp").join(name)
}

#[cfg(unix)]
fn existing_dev(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    for ancestor in path.ancestors() {
        if let Ok(meta) = std::fs::metadata(ancestor) {
            return Some(meta.dev());
        }
    }
    None
}

fn can_use_dir(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".write-probe-{}", std::process::id()));
    if std::fs::File::create(&probe).is_ok() {
        let _ = std::fs::remove_file(&probe);
        true
    } else {
        false
    }
}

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
