//! Pre-warm: fill the kernel caches for a pinned commit.
//!
//! Directory inodes, dentries, listings and negative entries are per
//! commit, so a worktree at the newest `main` would otherwise pay a
//! fresh crawl (architecture, section 5.5). After a pinned commit's
//! blobs are present and before its template is baked, the agent walks
//! the commit directory through the snap mount: it lists every
//! directory, probes in each the names tools look for, and reads every
//! file. Files whose inode the kernel already holds cost no request.
//!
//! The walk is plain file system calls, so it runs against any directory
//! on any OS.
//!
//! ## What the walk does, per directory
//!
//! 1. Lists it: the listing and one inode and dentry per entry.
//! 2. Looks up every probe name that the listing did not show: the
//!    negative entry.
//! 3. Reads every file to its end, which fills the page cache, and
//!    reads the target of every symlink. It never follows a symlink:
//!    a link may point out of the commit.
//!
//! Directories are handed between the readers through one queue; a
//! reader takes the directory that was found last, so the walk goes
//! deep first and the queue stays short.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};

use crate::AgentError;

/// What a pre-warm did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrewarmReport {
    /// Directories listed.
    pub directories: u64,
    /// Files read.
    pub files: u64,
    /// Bytes read.
    pub bytes: u64,
    /// Absent names probed.
    pub probes: u64,
}

impl PrewarmReport {
    fn add(&mut self, other: &PrewarmReport) {
        self.directories += other.directories;
        self.files += other.files;
        self.bytes += other.bytes;
        self.probes += other.probes;
    }
}

/// The size of a reader's buffer: one read call per megabyte of a file.
const BUFFER_BYTES: usize = 1 << 20;

/// The directories that wait for a reader.
struct Queue {
    state: Mutex<QueueState>,
    changed: Condvar,
}

struct QueueState {
    waiting: Vec<PathBuf>,
    /// Readers that are inside a directory: it may add to `waiting`.
    busy: u32,
    /// The first failure: every reader stops.
    failed: Option<AgentError>,
}

impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next directory, or `None` when the walk is over: nothing
    /// waits and no reader can add to it, or a reader failed.
    fn take(&self) -> Option<PathBuf> {
        let mut state = self.lock();
        loop {
            if state.failed.is_some() {
                return None;
            }
            if let Some(dir) = state.waiting.pop() {
                state.busy += 1;
                return Some(dir);
            }
            if state.busy == 0 {
                return None;
            }
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// A reader is done with a directory: what it found, or its failure.
    fn done(&self, found: Result<Vec<PathBuf>, AgentError>) {
        let mut state = self.lock();
        state.busy -= 1;
        match found {
            Ok(dirs) => state.waiting.extend(dirs),
            Err(error) => {
                state.failed.get_or_insert(error);
            }
        }
        drop(state);
        self.changed.notify_all();
    }
}

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> AgentError {
    let path = path.display().to_string();
    move |source| AgentError::Io { op, path, source }
}

/// Warm one directory. Returns the directories below it.
fn warm_dir(
    dir: &Path,
    probe_names: &[String],
    buffer: &mut [u8],
    report: &mut PrewarmReport,
) -> Result<Vec<PathBuf>, AgentError> {
    let mut below = Vec::new();
    let mut seen = vec![false; probe_names.len()];
    for entry in std::fs::read_dir(dir).map_err(io_error("list", dir))? {
        let entry = entry.map_err(io_error("list", dir))?;
        let name = entry.file_name();
        if let Some(at) = probe_names.iter().position(|probe| name == probe.as_str()) {
            seen[at] = true;
        }
        let path = entry.path();
        // The entry's own type: a symlink is never followed.
        let kind = entry.file_type().map_err(io_error("stat", &path))?;
        if kind.is_dir() {
            below.push(path);
        } else if kind.is_symlink() {
            std::fs::read_link(&path).map_err(io_error("read the link", &path))?;
            report.files += 1;
        } else if kind.is_file() {
            let mut file = File::open(&path).map_err(io_error("open", &path))?;
            loop {
                let read = file.read(buffer).map_err(io_error("read", &path))?;
                if read == 0 {
                    break;
                }
                report.bytes += read as u64;
            }
            report.files += 1;
        }
    }
    report.directories += 1;
    for (name, seen) in probe_names.iter().zip(seen) {
        if seen {
            continue;
        }
        let path = dir.join(name);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => report.probes += 1,
            // The listing raced a change, which a snapshot does not
            // have: the name is there and its entry is cached now.
            Ok(_) => {}
            Err(error) => return Err(io_error("probe", &path)(error)),
        }
    }
    Ok(below)
}

/// Walk `commit_dir`, the directory of one snapshot below the snap
/// mount.
///
/// `probe_names` are looked up in every directory so that their negative
/// entries are cached (`snapfs.prewarm_probe_names`). `threads` readers
/// run at once; their number and CPU placement are tuned in spike S16.
/// Fails on the first I/O error: a commit that cannot be read is not
/// warm, and the caller does not bake its template.
pub fn prewarm(
    commit_dir: &Path,
    probe_names: &[String],
    threads: u32,
) -> Result<PrewarmReport, AgentError> {
    // A commit directory that is not a directory fails here, by name.
    let root = std::fs::symlink_metadata(commit_dir).map_err(io_error("stat", commit_dir))?;
    if !root.is_dir() && !root.file_type().is_symlink() {
        return Err(AgentError::Invalid(format!("{} is not a directory", commit_dir.display())));
    }
    let queue = Queue {
        state: Mutex::new(QueueState {
            waiting: vec![commit_dir.to_path_buf()],
            busy: 0,
            failed: None,
        }),
        changed: Condvar::new(),
    };
    let total = Mutex::new(PrewarmReport::default());
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| {
                let mut buffer = vec![0u8; BUFFER_BYTES];
                let mut report = PrewarmReport::default();
                while let Some(dir) = queue.take() {
                    queue.done(warm_dir(&dir, probe_names, &mut buffer, &mut report));
                }
                total.lock().unwrap_or_else(PoisonError::into_inner).add(&report);
            });
        }
    });
    let state = queue.state.into_inner().unwrap_or_else(PoisonError::into_inner);
    match state.failed {
        Some(error) => Err(error),
        None => Ok(total.into_inner().unwrap_or_else(PoisonError::into_inner)),
    }
}

#[cfg(test)]
mod tests {
    use hr_common::error::Classify;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hyperrepod-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_walk_lists_every_directory_probes_absent_names_and_reads_every_file() {
        let dir = scratch("prewarm-walk");
        for path in ["src/deep/er", "docs", "empty"] {
            std::fs::create_dir_all(dir.join(path)).unwrap();
        }
        std::fs::write(dir.join("README.md"), b"12345").unwrap();
        std::fs::write(dir.join(".gitignore"), b"target/\n").unwrap();
        std::fs::write(dir.join("src/main.rs"), b"fn main() {}\n").unwrap();
        std::fs::write(dir.join("src/deep/er/x"), vec![7u8; 3 * BUFFER_BYTES + 5]).unwrap();
        std::fs::write(dir.join("docs/.ignore"), b"").unwrap();
        // A link out of the tree is read as a link and never followed;
        // one that points nowhere is no error.
        std::os::unix::fs::symlink("/", dir.join("docs/out")).unwrap();
        std::os::unix::fs::symlink("no/such/file", dir.join("dangling")).unwrap();

        let probes = names(&[".gitignore", ".ignore", ".git"]);
        for threads in [1, 4, 0] {
            let report = prewarm(&dir, &probes, threads).unwrap();
            // The root, src, src/deep, src/deep/er, docs, empty.
            assert_eq!(report.directories, 6, "{threads} threads");
            // Five files and two links.
            assert_eq!(report.files, 7);
            assert_eq!(report.bytes, 5 + 8 + 13 + 3 * BUFFER_BYTES as u64 + 5);
            // Three names in six directories, less the two that exist.
            assert_eq!(report.probes, 3 * 6 - 2);
        }
        assert_eq!(prewarm(&dir, &[], 2).unwrap().probes, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_commit_that_cannot_be_read_is_not_warm() {
        let dir = scratch("prewarm-fail");
        let absent = prewarm(&dir.join("no-such-commit"), &[], 2).unwrap_err();
        assert_eq!(absent.code(), "agent.io");
        std::fs::write(dir.join("file"), b"x").unwrap();
        let not_a_directory = prewarm(&dir.join("file"), &[], 2).unwrap_err();
        assert_eq!(not_a_directory.code(), "agent.invalid");

        // A directory that cannot be listed fails the walk, whichever
        // reader finds it. Root reads everything, so only another user
        // can see this.
        if hr_testkit::privilege::Privileges::detect().root {
            println!("SKIPPED: an unreadable directory needs a user that is not root");
        } else {
            use std::os::unix::fs::PermissionsExt;
            for path in ["a/b", "c/locked", "d"] {
                std::fs::create_dir_all(dir.join(path)).unwrap();
            }
            let locked = dir.join("c/locked");
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let error = prewarm(&dir, &names(&[".gitignore"]), 3).unwrap_err();
            assert_eq!(error.code(), "agent.io");
            assert!(error.to_string().contains("locked"), "{error}");
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
