//! Shared helpers for the tests that compare hr-core with stock git.
//!
//! Every test makes its own repository in its own temporary directory and
//! removes it when it ends, also when it fails. Git runs with an emptied
//! environment and a pinned configuration, so the user's git config, hooks
//! and locale cannot change a result.

// Not every test binary uses every helper.
#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use proptest::test_runner::{Config, RngSeed};

/// The seed the git comparisons start from. Set `PROPTEST_RNG_SEED` to
/// explore other cases and `PROPTEST_CASES` to run more of them.
const SEED: u64 = 0x6872_2d67_6974;

/// Fixed seed and few cases (each case runs several git processes); no
/// regression files next to the sources.
pub(crate) fn git_config(cases: u32) -> Config {
    let base = Config::default();
    let rng_seed =
        if base.rng_seed == RngSeed::Random { RngSeed::Fixed(SEED) } else { base.rng_seed };
    // `PROPTEST_CASES` raises the count; the default of 256 does not.
    let cases = if std::env::var_os("PROPTEST_CASES").is_some() { base.cases } else { cases };
    Config { cases, rng_seed, failure_persistence: None, ..base }
}

/// A directory under the system temp directory, removed on drop.
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(label: &str) -> TempDir {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("hr-core-test-{}-{unique}-{label}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Best effort: a leftover directory must not turn a pass into a failure.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Which of git's path protections a command runs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathRules {
    /// `core.protectHFS` and `core.protectNTFS` off: only the rules no
    /// setting turns off.
    Off,
    /// What stock git does on Linux when nothing is configured, stated
    /// explicitly: `core.protectNTFS` on, `core.protectHFS` off.
    LinuxDefaults,
    /// Neither setting passed: the defaults of the git binary on this
    /// machine.
    Unset,
}

/// An empty repository made by stock git, with a hermetic environment.
pub(crate) struct Repo {
    root: TempDir,
}

impl Repo {
    pub(crate) fn init(label: &str) -> Repo {
        let repo = Repo { root: TempDir::new(label) };
        repo.git(&["init", "--quiet", "."], b"");
        repo
    }

    pub(crate) fn path(&self) -> &Path {
        self.root.path()
    }

    /// Runs git in the repository with `stdin`, with the pinned
    /// environment and configuration and both path protections off, and
    /// returns what it did.
    fn run(&self, args: &[&str], stdin: &[u8]) -> std::process::Output {
        self.run_under(PathRules::Off, args, stdin)
    }

    /// Runs git in the repository with `stdin`, with the pinned
    /// environment and configuration and the path protections `rules`.
    fn run_under(&self, rules: PathRules, args: &[&str], stdin: &[u8]) -> std::process::Output {
        let mut command = Command::new("git");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .env("GIT_AUTHOR_NAME", "Hyperrepo Test")
            .env("GIT_AUTHOR_EMAIL", "test@hyperrepo.invalid")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_NAME", "Hyperrepo Test")
            .env("GIT_COMMITTER_EMAIL", "test@hyperrepo.invalid")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000");
        // Path rules that depend on the host would make the same test
        // accept different names on macOS and Linux, so a test names the
        // rules it compares with.
        match rules {
            PathRules::Off => {
                command.args(["-c", "core.protectHFS=false", "-c", "core.protectNTFS=false"]);
            }
            PathRules::LinuxDefaults => {
                command.args(["-c", "core.protectHFS=false", "-c", "core.protectNTFS=true"]);
            }
            PathRules::Unset => {}
        }
        let mut child = command
            .args(["-c", "core.ignoreCase=false", "-c", "core.precomposeUnicode=false"])
            .args(["-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false"])
            .args(["-c", "init.defaultBranch=main", "-c", "gc.auto=0"])
            .args(args)
            .current_dir(self.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Stdin is written from a thread of its own: an input longer than
        // a pipe buffer would otherwise block here while git blocks on a
        // full output pipe. A child that stops reading early closes the
        // pipe; its exit status says what happened, so a failed write is
        // not reported twice.
        let mut pipe = child.stdin.take().unwrap();
        let input = stdin.to_vec();
        let writer = std::thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
        let output = child.wait_with_output().unwrap();
        writer.join().unwrap();
        output
    }

    /// Runs git under the path protections `rules` and returns whether it
    /// succeeded, its standard output and its standard error: for commands
    /// whose refusal is the outcome a test compares.
    pub(crate) fn git_under(
        &self,
        rules: PathRules,
        args: &[&str],
        stdin: &[u8],
    ) -> (bool, Vec<u8>, String) {
        let output = self.run_under(rules, args, stdin);
        let stderr = String::from_utf8_lossy(&output.stderr).trim_end().to_owned();
        (output.status.success(), output.stdout, stderr)
    }

    /// Runs git in the repository with `stdin`, requires success and
    /// returns its standard output.
    pub(crate) fn git(&self, args: &[&str], stdin: &[u8]) -> Vec<u8> {
        let output = self.run(args, stdin);
        assert!(
            output.status.success(),
            "git {args:?} failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// What `git fsck` reports about the repository's objects, on either
    /// output stream, whatever its exit status.
    pub(crate) fn git_fsck_report(&self) -> String {
        let output = self.run(&["fsck", "--no-dangling"], b"");
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    /// Runs git in the repository with `stdin` and returns whether it
    /// succeeded and its standard output: for commands whose failure is
    /// one of the outcomes a test compares.
    pub(crate) fn git_outcome(&self, args: &[&str], stdin: &[u8]) -> (bool, Vec<u8>) {
        let mut child = Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .args(args)
            .current_dir(self.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The child may stop reading early; a closed pipe is not a failure
        // of the test.
        let _ = child.stdin.take().unwrap().write_all(stdin);
        let output = child.wait_with_output().unwrap();
        (output.status.success(), output.stdout)
    }

    /// Standard output of a git command as trimmed text.
    pub(crate) fn git_text(&self, args: &[&str], stdin: &[u8]) -> String {
        String::from_utf8(self.git(args, stdin)).unwrap().trim_end().to_owned()
    }
}

/// The stat data of one entry of an index file written by stock git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawIndexEntry {
    pub(crate) ctime_sec: u32,
    pub(crate) ctime_nsec: u32,
    pub(crate) mtime_sec: u32,
    pub(crate) mtime_nsec: u32,
    pub(crate) dev: u32,
    pub(crate) ino: u32,
    pub(crate) mode: u32,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) size: u32,
    pub(crate) path: Vec<u8>,
}

/// Reads the entries of an index file in format version 2, the version
/// stock git writes by default. Only what the tests compare is decoded.
pub(crate) fn read_index_v2(index_file: &Path) -> Vec<RawIndexEntry> {
    let data = std::fs::read(index_file).unwrap();
    let word = |at: usize| u32::from_be_bytes(data[at..at + 4].try_into().unwrap());
    assert_eq!(&data[..4], b"DIRC", "index signature");
    assert_eq!(word(4), 2, "index format version");
    let count = word(8);
    let mut entries = Vec::new();
    let mut at = 12;
    for _ in 0..count {
        let flags = u16::from_be_bytes(data[at + 60..at + 62].try_into().unwrap());
        let name_len = usize::from(flags & 0x0fff);
        assert!(name_len < 0x0fff, "long paths are not needed by these tests");
        entries.push(RawIndexEntry {
            ctime_sec: word(at),
            ctime_nsec: word(at + 4),
            mtime_sec: word(at + 8),
            mtime_nsec: word(at + 12),
            dev: word(at + 16),
            ino: word(at + 20),
            mode: word(at + 24),
            uid: word(at + 28),
            gid: word(at + 32),
            size: word(at + 36),
            path: data[at + 62..at + 62 + name_len].to_vec(),
        });
        // An entry is padded with 1 to 8 NUL bytes to a multiple of eight.
        at += (62 + name_len + 8) & !7;
    }
    entries
}
