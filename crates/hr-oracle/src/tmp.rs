//! Scratch directories.
//!
//! Hand written to avoid a dependency for forty lines of code.

use std::path::{Path, PathBuf};

use crate::error::{Error, IoContext, Result};

/// A scratch directory that removes itself. Hand written to avoid a
/// dependency for forty lines of code.
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
    keep: bool,
}

impl TempDir {
    /// Create a fresh directory under the system temp directory. The returned
    /// path is canonical, because git prints canonical paths and the oracle
    /// has to recognise them.
    pub fn new(prefix: &str) -> Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("{prefix}-{}-{n}-{nanos:x}", std::process::id()));
            match std::fs::create_dir(&candidate) {
                Ok(()) => {
                    let path = std::fs::canonicalize(&candidate)
                        .ctx(|| format!("canonicalize {}", candidate.display()))?;
                    return Ok(Self { path, keep: false });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(Error::io(format!("create {}", candidate.display()), e)),
            }
        }
        Err(Error::Environment("could not create a temporary directory".into()))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Leave the directory behind, for example to keep a divergence report.
    pub fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !self.keep {
            // Best effort: a leftover scratch directory is not worth a panic.
            let _ = remove_tree(&self.path);
        }
    }
}

/// Remove a directory tree even when an operation left read-only
/// directories behind. Missing is fine.
pub fn remove_tree(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(first) => {
            // Git writes pack files and loose objects read-only, which is
            // fine for removal on Unix, but be robust against a chmod left by
            // an interrupted run: make everything writable and try once more.
            make_writable(path);
            match std::fs::remove_dir_all(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(first),
            }
        }
    }
}

fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_dir() {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                make_writable(&entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_dirs_are_canonical_and_removed() {
        let path = {
            let tmp = TempDir::new("hr-oracle-tempdir").unwrap();
            assert_eq!(std::fs::canonicalize(tmp.path()).unwrap(), tmp.path());
            std::fs::create_dir_all(tmp.path().join("a/b")).unwrap();
            tmp.path().to_path_buf()
        };
        assert!(!path.exists());
        remove_tree(&path).unwrap();
    }
}
