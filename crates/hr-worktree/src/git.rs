//! The seam to the stock git binary.
//!
//! Hyperrepo shells out to stock git for everything with git semantics
//! (decision `rust-data-plane-shells-out-to-stock-git`). Every call goes
//! through [`GitRunner`], so that tests count and fake them, and so that
//! one place sets the hermetic environment.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use hr_common::error::{Classify, ErrorKind};

/// Why a git call failed.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// The git binary could not be started.
    #[error("start git {args:?}: {source}")]
    Spawn {
        /// The arguments.
        args: Vec<String>,
        /// The system error.
        source: std::io::Error,
    },
    /// Git exited with a failure status that the caller did not expect.
    #[error("git {args:?} exited with {code:?}: {stderr}")]
    Failed {
        /// The arguments.
        args: Vec<String>,
        /// The exit code, `None` when killed by a signal.
        code: Option<i32>,
        /// What git wrote to stderr, cut to 2,000 bytes.
        stderr: String,
    },
}

impl Classify for GitError {
    fn kind(&self) -> ErrorKind {
        match self {
            GitError::Spawn { .. } => ErrorKind::Unavailable,
            GitError::Failed { .. } => ErrorKind::Internal,
        }
    }

    fn code(&self) -> &'static str {
        match self {
            GitError::Spawn { .. } => "git.spawn",
            GitError::Failed { .. } => "git.failed",
        }
    }
}

/// What a git call returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutput {
    /// The exit code, `None` when killed by a signal.
    pub code: Option<i32>,
    /// Standard output.
    pub stdout: Vec<u8>,
    /// Standard error. Stock git reports `lstat` failures here and exits
    /// 0, so a caller that needs a truthful answer checks it is empty
    /// (architecture, section 5.7).
    pub stderr: Vec<u8>,
}

impl GitOutput {
    /// Exit code 0.
    #[must_use]
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// One git call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCall<'a> {
    /// The directory to run in.
    pub cwd: &'a Path,
    /// The arguments after `git`.
    pub args: &'a [&'a str],
    /// Extra environment, over the hermetic base.
    pub env: &'a [(&'a str, OsString)],
    /// The uid and gid to run as, when the caller is root and the
    /// worktree's owner is not.
    pub run_as: Option<(u32, u32)>,
}

/// The arguments, before the subcommand, of every git call made while a
/// worktree's claim is held or on behalf of a hook answer: the hook is
/// off. Git calls the hook when it loads an index that carries the
/// fsmonitor extension; a git that hyperrepo itself started must not ask
/// the agent about the worktree the agent is busy with
/// (`docs/design/02-crates-and-interfaces.md`, section 11).
pub const NO_HOOK: [&str; 2] = ["-c", "core.fsmonitor=false"];

/// Runs stock git.
pub trait GitRunner: Send + Sync {
    /// Run one git command to completion. A non-zero exit is not an
    /// error here: the caller reads [`GitOutput::code`].
    fn run(&self, call: &GitCall<'_>) -> Result<GitOutput, GitError>;
}

/// Runs the git binary named in the configuration, with an environment
/// that no user or system configuration can change: `GIT_CONFIG_NOSYSTEM`,
/// `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_TERMINAL_PROMPT=0`,
/// `GIT_OPTIONAL_LOCKS=0`, `LC_ALL=C`, and nothing inherited but `PATH`.
#[derive(Debug, Clone)]
pub struct SystemGit {
    program: PathBuf,
}

impl SystemGit {
    /// A runner for a git binary.
    #[must_use]
    pub fn new(program: &Path) -> SystemGit {
        SystemGit { program: program.to_path_buf() }
    }
}

impl GitRunner for SystemGit {
    fn run(&self, call: &GitCall<'_>) -> Result<GitOutput, GitError> {
        let mut command = Command::new(&self.program);
        command.current_dir(call.cwd).args(call.args).env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("LC_ALL", "C");
        for (name, value) in call.env {
            command.env(name, value);
        }
        if let Some((uid, gid)) = call.run_as {
            use std::os::unix::process::CommandExt;
            command.uid(uid).gid(gid);
        }
        let args = || call.args.iter().map(|arg| (*arg).to_owned()).collect();
        let output = command.output().map_err(|source| GitError::Spawn { args: args(), source })?;
        Ok(GitOutput { code: output.status.code(), stdout: output.stdout, stderr: output.stderr })
    }
}

/// A git that is a script: for tests of everything that calls git. It
/// records every call and answers each from a queue of outputs, or with
/// an empty success when the queue is empty.
#[derive(Debug, Default)]
pub struct ScriptedGit {
    state: Mutex<Scripted>,
}

#[derive(Debug, Default)]
struct Scripted {
    calls: Vec<Vec<String>>,
    outputs: VecDeque<Result<GitOutput, String>>,
}

impl ScriptedGit {
    /// A git that succeeds with no output.
    #[must_use]
    pub fn new() -> ScriptedGit {
        ScriptedGit::default()
    }

    fn with<T>(&self, action: impl FnOnce(&mut Scripted) -> T) -> T {
        action(&mut self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// Answer the next unanswered call with this exit code and output.
    pub fn then(&self, code: i32, stdout: &[u8], stderr: &[u8]) {
        let output =
            GitOutput { code: Some(code), stdout: stdout.to_vec(), stderr: stderr.to_vec() };
        self.with(|state| state.outputs.push_back(Ok(output)));
    }

    /// Fail the next unanswered call to start: the binary is missing.
    pub fn then_fail_to_start(&self, reason: &str) {
        self.with(|state| state.outputs.push_back(Err(reason.to_owned())));
    }

    /// The arguments of every call so far, in order.
    #[must_use]
    pub fn calls(&self) -> Vec<Vec<String>> {
        self.with(|state| state.calls.clone())
    }

    /// The calls that did not turn the hook off: under a claim there must
    /// be none.
    #[must_use]
    pub fn calls_with_hook(&self) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter(|args| !args.windows(2).any(|pair| pair == NO_HOOK))
            .collect()
    }
}

impl GitRunner for ScriptedGit {
    fn run(&self, call: &GitCall<'_>) -> Result<GitOutput, GitError> {
        let args: Vec<String> = call.args.iter().map(|arg| (*arg).to_owned()).collect();
        let next = self.with(|state| {
            state.calls.push(args.clone());
            state.outputs.pop_front()
        });
        match next {
            None => Ok(GitOutput { code: Some(0), stdout: Vec::new(), stderr: Vec::new() }),
            Some(Ok(output)) => Ok(output),
            Some(Err(reason)) => {
                Err(GitError::Spawn { args, source: std::io::Error::other(reason) })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scripted_git_records_calls_and_plays_its_script() {
        let git = ScriptedGit::new();
        let cwd = std::env::temp_dir();
        let call = |args: &[&str]| git.run(&GitCall { cwd: &cwd, args, env: &[], run_as: None });
        git.then(1, b"", b"fatal: not a git repository\n");
        git.then_fail_to_start("no such file");
        let failed = call(&["-c", "core.fsmonitor=false", "status", "--porcelain=v2"]).unwrap();
        assert!(!failed.success() && failed.stderr.starts_with(b"fatal"));
        assert_eq!(call(&["version"]).unwrap_err().code(), "git.spawn");
        assert!(call(&["rev-parse", "HEAD"]).unwrap().success());
        assert_eq!(git.calls().len(), 3);
        // Two of the three calls would have asked the hook.
        assert_eq!(git.calls_with_hook().len(), 2);
    }

    #[test]
    fn system_git_runs_hermetically_and_reports_a_missing_binary() {
        let git = SystemGit::new(Path::new("git"));
        let cwd = std::env::temp_dir();
        let output = git
            .run(&GitCall {
                cwd: &cwd,
                args: &["config", "--global", "--list"],
                env: &[],
                run_as: None,
            })
            .unwrap();
        // The global config is /dev/null: nothing of the user's leaks in.
        assert!(output.success() && output.stdout.is_empty(), "{output:?}");
        let missing = SystemGit::new(Path::new("/no/such/git"));
        let error = missing
            .run(&GitCall { cwd: &cwd, args: &["version"], env: &[], run_as: None })
            .unwrap_err();
        assert_eq!(error.code(), "git.spawn");
    }
}
