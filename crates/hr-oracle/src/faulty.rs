//! Deliberately broken subject providers.
//!
//! An oracle that has never caught anything proves nothing. Each fault here
//! injects exactly one class of defect that a lazy mount could plausibly
//! have, and the self-tests require the oracle to report it. These providers
//! have no other use.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::error::{Error, IoContext, Result};
use crate::ops::Op;
use crate::provider::{Provider, ProviderCtx, plain_checkout};
use crate::tmp::remove_tree;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fault {
    /// The first content write is acknowledged and silently dropped.
    DropWrite,
    /// `chmod +x` is acknowledged but the executable bit never appears.
    LoseExec,
    /// After an overwrite, one path keeps serving its old content, with a
    /// fresh mtime as if the write had happened.
    StaleContent,
    /// `core.fsmonitor` points at a hook that always answers "nothing
    /// changed", so git stops looking at tracked files.
    BlindFsmonitor,
    /// The fsmonitor hook is honest about tracked paths and never names a
    /// directory whose entries changed, with the untracked cache on: git
    /// keeps trusting cached directory listings and misses new files.
    StaleUntrackedCache,
    /// The checkout left one tracked path out and told git not to look
    /// (skip-worktree), so status stays clean while the file is missing.
    SkippedPath,
    /// `core.checkStat=minimal` and `core.trustctime=false` with base files
    /// dated in the past: a same-size rewrite that restores mtime looks
    /// clean to git, while the reference twin catches it through ctime.
    MinimalStat,
    /// One tracked file holds other bytes of the right size, with stat data
    /// git accepts, as a lazy mount that fetched the wrong blob would serve
    /// it. Git never reads the file, so only a content hash can tell.
    WrongContent,
}

impl Fault {
    pub const ALL: [Self; 8] = [
        Self::DropWrite,
        Self::LoseExec,
        Self::StaleContent,
        Self::BlindFsmonitor,
        Self::StaleUntrackedCache,
        Self::SkippedPath,
        Self::MinimalStat,
        Self::WrongContent,
    ];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::DropWrite => "drop-write",
            Self::LoseExec => "lose-exec",
            Self::StaleContent => "stale-content",
            Self::BlindFsmonitor => "blind-fsmonitor",
            Self::StaleUntrackedCache => "stale-untracked-cache",
            Self::SkippedPath => "skipped-path",
            Self::MinimalStat => "minimal-stat",
            Self::WrongContent => "wrong-content",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.name() == name)
    }
}

/// What a faulty subject does with a file operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Intercept {
    Apply,
    /// Report success without doing anything.
    Skip,
    /// Do something else instead.
    Replace(Op),
}

/// The faults that live in how file operations reach the worktree. The twin
/// asks the injector before applying a file operation; providers of real
/// subjects have no such seam.
#[derive(Debug)]
pub(crate) struct Injector {
    fault: Fault,
    /// DropWrite: whether the one write has been dropped already.
    fired: bool,
    /// StaleContent: the one path that serves stale content.
    stale_path: Option<String>,
}

impl Injector {
    /// `None` for faults that are set up once at creation and need nothing
    /// done per operation.
    pub(crate) fn for_fault(fault: Fault) -> Option<Self> {
        matches!(fault, Fault::DropWrite | Fault::LoseExec | Fault::StaleContent).then_some(Self {
            fault,
            fired: false,
            stale_path: None,
        })
    }

    pub(crate) fn intercept(&mut self, op: &Op) -> Intercept {
        match (self.fault, op) {
            (
                Fault::DropWrite,
                Op::Create { .. } | Op::Overwrite { .. } | Op::Append { .. } | Op::WriteText { .. },
            ) if !self.fired => {
                self.fired = true;
                Intercept::Skip
            }
            (Fault::LoseExec, Op::Chmod { exec: true, .. }) => Intercept::Skip,
            (Fault::StaleContent, Op::Overwrite { path, .. }) => {
                let stale = self.stale_path.get_or_insert_with(|| path.clone());
                if stale == path {
                    Intercept::Replace(Op::Touch { path: path.clone() })
                } else {
                    Intercept::Apply
                }
            }
            _ => Intercept::Apply,
        }
    }
}

#[derive(Debug)]
pub struct FaultyProvider {
    fault: Fault,
}

impl FaultyProvider {
    #[must_use]
    pub fn new(fault: Fault) -> Self {
        Self { fault }
    }
}

fn fail(message: impl Into<String>) -> Error {
    Error::Provider { provider: "faulty".into(), message: message.into() }
}

/// Paths in the index, as git reports them.
fn tracked_paths(ctx: &ProviderCtx<'_>) -> Result<Vec<String>> {
    let out = ctx.env.git_ok(ctx.worktree, 0, &["ls-files", "-z"])?;
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .filter_map(|p| String::from_utf8(p.to_vec()).ok())
        .collect())
}

/// Install `script` as the repository's fsmonitor hook, protocol version 2:
/// the hook prints a token, a NUL, then the changed paths.
fn install_fsmonitor_hook(ctx: &ProviderCtx<'_>, name: &str, script: &str) -> Result<()> {
    let hook = ctx.scratch.join(name);
    std::fs::write(&hook, script).ctx(|| format!("write {}", hook.display()))?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
        .ctx(|| format!("chmod {}", hook.display()))?;
    let hook = hook.to_string_lossy().into_owned();
    ctx.env.git_ok(ctx.worktree, 0, &["config", "core.fsmonitor", &hook])?;
    ctx.env.git_ok(ctx.worktree, 0, &["config", "core.fsmonitorHookVersion", "2"])?;
    Ok(())
}

fn setup_blind_fsmonitor(ctx: &ProviderCtx<'_>) -> Result<()> {
    // This hook lists no path, whatever happened since the token it was
    // given.
    install_fsmonitor_hook(ctx, "blind-fsmonitor.sh", "#!/bin/sh\nprintf 'blind\\0'\n")
}

fn setup_stale_untracked_cache(ctx: &ProviderCtx<'_>) -> Result<()> {
    // Honest about tracked paths: git itself, with the monitor off, lists
    // every entry whose stat data differs from the index. A new untracked
    // file is in no index, so its directory is never named.
    let git = ctx.env.git_program().to_string_lossy().replace('\'', "'\\''");
    let script = format!(
        "#!/bin/sh\nprintf 'stale\\0'\nexec '{git}' -c core.fsmonitor=false diff-files --name-only -z\n"
    );
    install_fsmonitor_hook(ctx, "tracked-only-fsmonitor.sh", &script)?;
    ctx.env.git_ok(ctx.worktree, 0, &["config", "core.untrackedCache", "true"])?;
    // Prime the untracked cache and the token, as a provisioned index would
    // be: the first status builds the cache, the second finds it valid.
    ctx.env.git_ok(ctx.worktree, 0, &["status"])?;
    ctx.env.git_ok(ctx.worktree, 0, &["status"])?;
    Ok(())
}

/// The first tracked regular file that is not a dotfile: changing how git
/// sees `.gitattributes` or `.gitignore` would be a different defect.
fn victim(ctx: &ProviderCtx<'_>, accept: impl Fn(&std::fs::Metadata) -> bool) -> Result<String> {
    tracked_paths(ctx)?
        .into_iter()
        .find(|p| {
            !p.rsplit('/').next().unwrap_or(p).starts_with('.')
                && std::fs::symlink_metadata(ctx.worktree.join(p))
                    .is_ok_and(|m| m.file_type().is_file() && accept(&m))
        })
        .ok_or_else(|| fail("the source has no tracked regular file to break"))
}

fn setup_skipped_path(ctx: &ProviderCtx<'_>) -> Result<()> {
    let victim = victim(ctx, |_| true)?;
    ctx.env.git_ok(ctx.worktree, 0, &["update-index", "--skip-worktree", "--", &victim])?;
    let path = ctx.worktree.join(&victim);
    std::fs::remove_file(&path).ctx(|| format!("remove {}", path.display()))
}

/// Give every tracked file an mtime clearly in the past, as a lazy mount
/// does for unmodified files, and let git record it. That also takes the
/// files out of git's racy window, where git would compare content and mask
/// a stat defect by accident.
fn backdate_tracked_files(ctx: &ProviderCtx<'_>) -> Result<SystemTime> {
    let past = SystemTime::now() - Duration::from_secs(86_400);
    for rel in tracked_paths(ctx)? {
        let path = ctx.worktree.join(&rel);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_file() {
            set_mtime(&path, past)?;
        }
    }
    // Content is unchanged, so this only refreshes the stat data in the
    // index.
    ctx.env.git_ok(ctx.worktree, 0, &["update-index", "-q", "--refresh"])?;
    Ok(past)
}

fn set_mtime(path: &Path, time: SystemTime) -> Result<()> {
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(time))
        .ctx(|| format!("set mtime of {}", path.display()))
}

fn setup_minimal_stat(ctx: &ProviderCtx<'_>) -> Result<()> {
    ctx.env.git_ok(ctx.worktree, 0, &["config", "core.checkStat", "minimal"])?;
    ctx.env.git_ok(ctx.worktree, 0, &["config", "core.trustctime", "false"])?;
    backdate_tracked_files(ctx).map(|_| ())
}

fn setup_wrong_content(ctx: &ProviderCtx<'_>) -> Result<()> {
    // Without ctime, a rewrite in place that keeps size and mtime leaves
    // nothing in the stat data for git to notice.
    ctx.env.git_ok(ctx.worktree, 0, &["config", "core.trustctime", "false"])?;
    let past = backdate_tracked_files(ctx)?;
    let victim = victim(ctx, |m| m.len() >= 8)?;
    let path = ctx.worktree.join(&victim);
    let mut bytes = std::fs::read(&path).ctx(|| format!("read {}", path.display()))?;
    for byte in bytes.iter_mut().take(8) {
        *byte = if *byte == b'#' { b'%' } else { b'#' };
    }
    std::fs::write(&path, bytes).ctx(|| format!("write {}", path.display()))?;
    set_mtime(&path, past)
}

impl Provider for FaultyProvider {
    fn create(&mut self, ctx: &ProviderCtx<'_>) -> Result<()> {
        plain_checkout(ctx)?;
        match self.fault {
            Fault::BlindFsmonitor => setup_blind_fsmonitor(ctx),
            Fault::StaleUntrackedCache => setup_stale_untracked_cache(ctx),
            Fault::SkippedPath => setup_skipped_path(ctx),
            Fault::MinimalStat => setup_minimal_stat(ctx),
            Fault::WrongContent => setup_wrong_content(ctx),
            Fault::DropWrite | Fault::LoseExec | Fault::StaleContent => Ok(()),
        }
    }

    fn remove(&mut self, ctx: &ProviderCtx<'_>) -> Result<()> {
        remove_tree(ctx.worktree).ctx(|| format!("remove {}", ctx.worktree.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::Content;

    fn injector(fault: Fault) -> Injector {
        Injector::for_fault(fault).unwrap()
    }

    #[test]
    fn names_round_trip() {
        for fault in Fault::ALL {
            assert_eq!(Fault::parse(fault.name()), Some(fault));
        }
        assert_eq!(Fault::parse("nope"), None);
    }

    #[test]
    fn only_operation_faults_have_an_injector() {
        let with: Vec<Fault> =
            Fault::ALL.into_iter().filter(|f| Injector::for_fault(*f).is_some()).collect();
        assert_eq!(with, [Fault::DropWrite, Fault::LoseExec, Fault::StaleContent]);
    }

    #[test]
    fn drop_write_fires_exactly_once() {
        let mut p = injector(Fault::DropWrite);
        let write = Op::Create { path: "a".into(), content: Content::text(1, 1) };
        assert_eq!(p.intercept(&Op::Delete { path: "a".into() }), Intercept::Apply);
        assert_eq!(p.intercept(&write), Intercept::Skip);
        assert_eq!(p.intercept(&write), Intercept::Apply);
    }

    #[test]
    fn stale_content_sticks_to_one_path() {
        let mut p = injector(Fault::StaleContent);
        let over = |path: &str| Op::Overwrite { path: path.into(), content: Content::text(1, 1) };
        assert_eq!(p.intercept(&over("a")), Intercept::Replace(Op::Touch { path: "a".into() }));
        assert_eq!(p.intercept(&over("b")), Intercept::Apply);
        assert_eq!(p.intercept(&over("a")), Intercept::Replace(Op::Touch { path: "a".into() }));
    }

    #[test]
    fn lose_exec_only_drops_plus_x() {
        let mut p = injector(Fault::LoseExec);
        assert_eq!(p.intercept(&Op::Chmod { path: "a".into(), exec: true }), Intercept::Skip);
        assert_eq!(p.intercept(&Op::Chmod { path: "a".into(), exec: false }), Intercept::Apply);
    }
}
