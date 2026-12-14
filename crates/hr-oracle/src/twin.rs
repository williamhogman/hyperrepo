//! One twin: a worktree in its own repository, plus the state the oracle
//! keeps for it between steps.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::error::{Error, IoContext, Result};
use crate::exec::{FsState, apply_file_op, error_label, leave_second_of, resolve};
use crate::faulty::{Injector, Intercept};
use crate::gitenv::{GitEnv, GitOutput};
use crate::ops::{GitOp, Op};
use crate::provider::{Provider, ProviderCtx};
use crate::tmp::remove_tree;
use crate::trace2::Trace2Summary;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Reference,
    Subject,
}

impl Role {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Reference => "reference",
            Self::Subject => "subject",
        }
    }
}

/// Result of applying one operation to one twin, already normalized.
///
/// For a git operation this is the process result. For a file operation
/// `code` is 0 or 1 and `stderr` holds the error number and kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpOutcome {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl OpOutcome {
    fn ok() -> Self {
        Self { code: 0, stdout: Vec::new(), stderr: Vec::new() }
    }
}

/// Where a twin was made from. Owned, so the twin can rebuild a
/// [`ProviderCtx`] at any time.
#[derive(Debug, Clone)]
pub struct Origin {
    pub source: PathBuf,
    pub commit: String,
}

#[derive(Debug)]
pub struct Twin {
    role: Role,
    pub worktree: PathBuf,
    /// Absolute git directory of the worktree, as git itself reports it.
    pub gitdir: PathBuf,
    /// Absolute common directory: the same as `gitdir` except in a linked
    /// worktree.
    common_dir: PathBuf,
    scratch: PathBuf,
    home: PathBuf,
    origin: Origin,
    fs: FsState,
    provider: Box<dyn Provider>,
    injector: Option<Injector>,
    extra_env: Vec<(String, OsString)>,
    trace_file: Option<PathBuf>,
    removed: bool,
}

fn replace_bytes(haystack: &[u8], needle: &[u8], with: &[u8]) -> Vec<u8> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return haystack.to_vec();
    }
    let mut out = Vec::with_capacity(haystack.len());
    let mut i = 0;
    while i < haystack.len() {
        if haystack[i..].starts_with(needle) {
            out.extend_from_slice(with);
            i += needle.len();
        } else {
            out.push(haystack[i]);
            i += 1;
        }
    }
    out
}

impl Twin {
    /// Create a twin under `home` (which must not exist yet): the worktree
    /// goes to `home/wt`, provider files to `home/scratch`.
    pub fn create(
        role: Role,
        mut provider: Box<dyn Provider>,
        env: &GitEnv,
        origin: Origin,
        home: &Path,
        trace2: bool,
    ) -> Result<Self> {
        let worktree = home.join("wt");
        let scratch = home.join("scratch");
        std::fs::create_dir_all(&scratch).ctx(|| format!("create {}", scratch.display()))?;
        let ctx = ProviderCtx {
            env,
            source: &origin.source,
            commit: &origin.commit,
            worktree: &worktree,
            scratch: &scratch,
        };
        let mut extra_env = provider.env(&ctx);
        let trace_file = trace2.then(|| home.join("trace2.jsonl"));
        if let Some(file) = &trace_file {
            extra_env.push(("GIT_TRACE2_EVENT".into(), file.clone().into_os_string()));
        }
        if let Err(err) = provider.create(&ctx) {
            // Do not leave a half made worktree behind. The directory is
            // only removed when the provider says its part is gone.
            if provider.remove(&ctx).is_ok() {
                let _ = remove_tree(home);
            }
            return Err(err);
        }
        let mut twin = Self {
            role,
            worktree,
            gitdir: PathBuf::new(),
            common_dir: PathBuf::new(),
            scratch,
            home: home.to_path_buf(),
            origin,
            fs: FsState::default(),
            provider,
            injector: None,
            extra_env,
            trace_file,
            removed: false,
        };
        // The worktree must be the top level of a repository of its own.
        // Anything else means the provider did not deliver, and no further
        // git command may run there.
        let out = env.git(
            &twin.worktree,
            0,
            &["rev-parse", "--absolute-git-dir", "--show-toplevel", "--git-common-dir"],
            &[],
        )?;
        let text = out.stdout_text();
        let mut lines = text.lines();
        let gitdir = lines.next().map(PathBuf::from);
        let toplevel = lines.next().and_then(|l| std::fs::canonicalize(l).ok());
        // Relative to the worktree when it is the plain `.git`.
        let common = lines.next().map(|l| twin.worktree.join(l));
        let expected = std::fs::canonicalize(&twin.worktree).ok();
        match gitdir {
            Some(gitdir) if out.ok() && toplevel.is_some() && toplevel == expected => {
                twin.common_dir = common
                    .and_then(|c| std::fs::canonicalize(c).ok())
                    .unwrap_or_else(|| gitdir.clone());
                twin.gitdir = gitdir;
            }
            _ => {
                let message = format!(
                    "{} is not a git worktree after create: {}",
                    twin.worktree.display(),
                    String::from_utf8_lossy(&out.stderr).trim_end()
                );
                let _ = twin.remove(env);
                return Err(Error::Provider { provider: role.name().into(), message });
            }
        }
        // Setup noise is not part of any step.
        let _ = twin.take_trace();
        Ok(twin)
    }

    /// Let a faulty subject tamper with file operations on their way in.
    #[must_use]
    pub(crate) fn with_injector(mut self, injector: Option<Injector>) -> Self {
        self.injector = injector;
        self
    }

    #[must_use]
    pub fn is_reference(&self) -> bool {
        self.role == Role::Reference
    }

    fn ctx<'a>(
        env: &'a GitEnv,
        origin: &'a Origin,
        worktree: &'a Path,
        scratch: &'a Path,
    ) -> ProviderCtx<'a> {
        ProviderCtx { env, source: &origin.source, commit: &origin.commit, worktree, scratch }
    }

    /// Replace the absolute paths that necessarily differ between twins.
    ///
    /// Stock git prints a path inside the git directory relative to the
    /// worktree (`.git/rebase-merge`) when the git directory is the plain
    /// `<worktree>/.git`, and absolute when it is anywhere else. Both must
    /// come out the same, so the git directory, wherever it is, becomes
    /// `.git`. In a linked worktree the common directory is a third path;
    /// it becomes `.git` as well. The worktree path becomes `<WT>`.
    #[must_use]
    pub fn normalize(&self, bytes: &[u8]) -> Vec<u8> {
        let gitdir = self.gitdir.as_os_str().as_encoded_bytes();
        let common = self.common_dir.as_os_str().as_encoded_bytes();
        let worktree = self.worktree.as_os_str().as_encoded_bytes();
        // Longest first: a linked worktree's git directory lies below the
        // common directory, a plain one below the worktree.
        let mut out = replace_bytes(bytes, gitdir, b".git");
        if common != gitdir {
            out = replace_bytes(&out, common, b".git");
        }
        replace_bytes(&out, worktree, b"<WT>")
    }

    /// Run git in the worktree with this twin's environment.
    pub fn git(
        &self,
        env: &GitEnv,
        step: u64,
        args: &[&str],
        optional_locks: bool,
    ) -> Result<GitOutput> {
        if optional_locks {
            env.git(&self.worktree, step, args, &self.extra_env)
        } else {
            let mut extra = self.extra_env.clone();
            extra.push(("GIT_OPTIONAL_LOCKS".into(), "0".into()));
            env.git(&self.worktree, step, args, &extra)
        }
    }

    /// The path whose index entry must not be racy when `op` runs, if `op`
    /// is one whose visibility to git can hang on that alone.
    ///
    /// Git verifies an entry by content when the entry's mtime is not older
    /// than the index file ("racy"). A change that keeps size and mtime is
    /// then seen through content even by a git that was told to trust
    /// nothing else (`core.checkStat=minimal`, `core.trustctime=false`),
    /// and missed by that git as soon as the index is a second newer.
    /// Whether the index is newer is a matter of timing, so the oracle's
    /// verdict on a subject with such settings would follow the clock.
    fn racy_target(&self, op: &Op) -> Option<PathBuf> {
        let regular = |rel: &str| {
            let path = resolve(&self.worktree, rel).ok()?;
            let meta = std::fs::symlink_metadata(&path).ok()?;
            meta.file_type().is_file().then_some((path, meta))
        };
        match op {
            Op::RewriteSameSize { path, restore_mtime: true, .. } => regular(path).map(|(p, _)| p),
            Op::CopyPreserve { src, dst } | Op::RenameOver { from: src, to: dst } => {
                let (_, source) = regular(src)?;
                let (target, replaced) = regular(dst)?;
                (source.len() == replaced.len() && source.mtime() == replaced.mtime())
                    .then_some(target)
            }
            _ => None,
        }
    }

    /// Take `path`'s index entry out of git's racy window: wait until the
    /// clock has left the second of the file's mtime, then have stock git
    /// write the index, so that the index file is newer than the entry in
    /// whole seconds. Both twins run the same command.
    fn close_racy_window(&self, env: &GitEnv, step: u64, path: &Path) -> Result<Option<Vec<u8>>> {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            leave_second_of(&meta);
        }
        let out = self.git(env, step, &["update-index", "--force-write-index"], true)?;
        Ok((!out.ok()).then(|| {
            let mut note = format!("index write failed (exit {}): ", out.code).into_bytes();
            note.extend_from_slice(&self.normalize(&out.stderr));
            note
        }))
    }

    /// Wait until the clock has left the second of the newest timestamp of
    /// the file `git mv` is about to rename.
    ///
    /// The rename changes the ctime of the inode, like a rename by any
    /// other program. Stock git then records the new stat data for the
    /// moved entry, unless a monitor is on: git does not re-read an entry
    /// the monitor has not named, so the entry keeps the old ctime. Whether
    /// old and new differ in whole seconds, and so whether `git diff-files`
    /// lists the entry afterwards, would depend on the second the command
    /// ran in. After this wait they always differ. A directory needs no
    /// wait: renaming it leaves the inodes below it alone.
    fn leave_second_of_moved_file(&self, from: &str) {
        if let Ok(path) = resolve(&self.worktree, from)
            && let Ok(meta) = std::fs::symlink_metadata(path)
            && !meta.file_type().is_dir()
        {
            leave_second_of(&meta);
        }
    }

    /// Apply one operation and report what happened.
    pub fn apply(&mut self, env: &GitEnv, step: u64, op: &Op) -> Result<OpOutcome> {
        match op {
            Op::Git(git_op) => {
                self.fs.leave_second_of_linked_inodes();
                if let GitOp::Mv { from, .. } = git_op {
                    self.leave_second_of_moved_file(from);
                }
                let argv = git_op.argv();
                let args: Vec<&str> = argv.iter().map(String::as_str).collect();
                let out = self.git(env, step, &args, true)?;
                Ok(OpOutcome {
                    code: out.code,
                    stdout: self.normalize(&out.stdout),
                    stderr: self.normalize(&out.stderr),
                })
            }
            Op::SubjectEvent { name } => {
                if self.role == Role::Subject {
                    let ctx = Self::ctx(env, &self.origin, &self.worktree, &self.scratch);
                    self.provider.event(&ctx, name)?;
                }
                Ok(OpOutcome::ok())
            }
            _ => {
                let index_note = match self.racy_target(op) {
                    Some(path) => self.close_racy_window(env, step, &path)?,
                    None => None,
                };
                let intercept =
                    self.injector.as_mut().map_or(Intercept::Apply, |i| i.intercept(op));
                let result = match intercept {
                    Intercept::Apply => apply_file_op(&self.worktree, op, &mut self.fs),
                    Intercept::Skip => Ok(()),
                    Intercept::Replace(other) => {
                        apply_file_op(&self.worktree, &other, &mut self.fs)
                    }
                };
                let mut outcome = match result {
                    Ok(()) => OpOutcome::ok(),
                    Err(err) => OpOutcome {
                        code: 1,
                        stdout: Vec::new(),
                        stderr: error_label(&err).into_bytes(),
                    },
                };
                if let Some(note) = index_note {
                    outcome.stdout = note;
                }
                Ok(outcome)
            }
        }
    }

    /// Where an operation path really is in this twin, relative to the
    /// worktree root, with symlinked parent directories followed.
    #[must_use]
    pub fn resolve_relative(&self, rel: &str) -> Option<String> {
        crate::exec::resolve_relative(&self.worktree, rel)
    }

    /// Give the provider a chance to flush before the twin is observed.
    pub fn settle(&mut self, env: &GitEnv) -> Result<()> {
        let ctx = Self::ctx(env, &self.origin, &self.worktree, &self.scratch);
        self.provider.settle(&ctx)
    }

    /// Slots with an open handle, for the generator.
    #[must_use]
    pub fn open_slots(&self) -> Vec<u8> {
        self.fs.open_slots()
    }

    /// Parse and clear the trace2 events git wrote since the last call.
    #[must_use]
    pub fn take_trace(&self) -> Option<Trace2Summary> {
        let file = self.trace_file.as_ref()?;
        let text = std::fs::read(file).unwrap_or_default();
        let _ = std::fs::remove_file(file);
        Some(Trace2Summary::parse(&text))
    }

    /// Stop looking after the twin without tearing it down, so that a
    /// diverged pair can be inspected. Open handles are closed.
    pub fn abandon(&mut self) {
        self.fs = FsState::default();
        self.removed = true;
    }

    /// Tear the twin down through its provider and remove its directory.
    pub fn remove(&mut self, env: &GitEnv) -> Result<()> {
        if self.removed {
            return Ok(());
        }
        self.removed = true;
        // Close handles first: some file systems refuse to unmount or remove
        // while files are open.
        self.fs = FsState::default();
        let ctx = Self::ctx(env, &self.origin, &self.worktree, &self.scratch);
        // When the provider could not take its worktree down, something of
        // it may still be attached there (a mount). Removing the directory
        // tree then would delete through it, so the tree is left alone.
        self.provider.remove(&ctx).map_err(|err| match err {
            Error::Provider { provider, message } => Error::Provider {
                provider,
                message: format!("{message}; {} was left in place", self.home.display()),
            },
            other => other,
        })?;
        remove_tree(&self.home).ctx(|| format!("remove {}", self.home.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::replace_bytes;

    #[test]
    fn replace_bytes_replaces_every_occurrence() {
        assert_eq!(replace_bytes(b"a/x/b /x/c", b"/x", b"<W>"), b"a<W>/b <W>/c");
        assert_eq!(replace_bytes(b"abc", b"", b"z"), b"abc");
        assert_eq!(replace_bytes(b"ab", b"abc", b"z"), b"ab");
    }
}
