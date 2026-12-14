//! The hand-made linked-worktree gitdir and the pinned configuration.
//!
//! Stock git accepts a linked worktree whose admin directory was written
//! by hand: `git worktree list` shows it, and with a `locked` file
//! neither `git worktree prune` nor gc removes it while its mount is
//! absent (git-index-contract spike, `hr-mkwt`; lazy-worktree-prototype,
//! `worktree.rs`). Writing it by hand costs 38 to 57 µs where
//! `git worktree add` costs seconds.
//!
//! Files of the gitdir `<common dir>/worktrees/<id>/`:
//!
//! | File | Content |
//! | --- | --- |
//! | `HEAD` | `<40 hex>\n` detached, or `ref: refs/heads/<branch>\n` |
//! | `commondir` | `../..\n` |
//! | `gitdir` | `<slot path>/.git\n` |
//! | `locked` | `hyperrepo: the mount may be absent\n` |
//! | `config.worktree` | `[core]\n\tfsmonitor = <hook command>\n` |
//! | `index` | delivered from a template, or written natively |
//!
//! and in the upper: `.git`, holding `gitdir: <gitdir>\n`.
//!
//! All of it is written before the mount exists and never again
//! (INV-GIT-OWNS-STATE). Nothing is synced.

use std::path::{Path, PathBuf};

use hr_common::WorktreeId;
use hr_core::Oid;

use crate::WorktreeError;
use crate::git::{GitCall, GitError, GitOutput, GitRunner};

/// The content of the `locked` file.
pub const LOCKED_REASON: &str = "hyperrepo: the mount may be absent\n";

/// A configuration key with its pinned value.
pub type Pinned = (&'static str, &'static str);

/// The shared configuration of the common dir (architecture, section
/// 7.7). [`audit_config`] compares every worktree with this list.
pub const PINNED_COMMON: &[Pinned] = &[
    ("core.repositoryformatversion", "1"),
    ("extensions.worktreeConfig", "true"),
    ("core.filemode", "true"),
    ("core.symlinks", "true"),
    ("core.fsmonitorHookVersion", "2"),
    ("core.untrackedCache", "true"),
    ("core.splitIndex", "false"),
    ("index.version", "4"),
    ("index.skipHash", "true"),
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
    ("lfs.setlockablereadonly", "false"),
];

/// Keys that must never be set in the shared configuration, with the
/// reason. `core.bare` makes every linked worktree report itself bare;
/// the rest are the hidden modes of R-ENG-NO-HIDDEN-GIT-MODES.
pub const FORBIDDEN_COMMON: &[Pinned] = &[
    ("core.bare", "every linked worktree would report itself bare"),
    ("core.sparseCheckout", "R-ENG-NO-HIDDEN-GIT-MODES"),
    ("index.sparse", "R-ENG-NO-HIDDEN-GIT-MODES"),
    ("core.checkStat", "git stat settings stay at defaults (section 7.4)"),
    ("core.trustctime", "git stat settings stay at defaults (section 7.4)"),
    ("extensions.partialClone", "R-ENG-NO-HIDDEN-GIT-MODES"),
];

/// The per-worktree key: the hook and its caller identity.
pub const WORKTREE_FSMONITOR_KEY: &str = "core.fsmonitor";

/// The one remote of a common dir.
///
/// Its URL is the node mirror, a local path: a `git fetch` by a user
/// reads the mirror the agent keeps fresh and never the network. Its
/// push URL is the upstream (`repo.push_url`): write-back is plain
/// `git push`, with no hyperrepo code on the path (architecture, section
/// 7.8). `refs/remotes/origin/*` live in the common dir, where every
/// worktree sees them, and are advanced by the agent's ref watch with
/// stock `git update-ref`; nothing but stock git writes them.
///
/// The removal guard's "unpushed" is defined on them: HEAD is not
/// reachable from any `refs/remotes/origin/*`.
pub const REMOTE: &str = "origin";

/// The refspec of [`REMOTE`]: the standard one.
pub const REMOTE_FETCH: &str = "+refs/heads/*:refs/remotes/origin/*";

/// What HEAD of a new worktree is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Head {
    /// Detached at a commit.
    Detached(Oid),
    /// On a branch. The caller has checked that no other worktree has it
    /// and has created it with stock `git update-ref` if it is new.
    Branch(String),
}

impl Head {
    /// The content of the `HEAD` file.
    #[must_use]
    pub fn file_content(&self) -> String {
        match self {
            Head::Detached(commit) => format!("{commit}\n"),
            Head::Branch(branch) => format!("ref: refs/heads/{branch}\n"),
        }
    }
}

/// Everything a gitdir is written from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDirSpec {
    /// The worktree.
    pub worktree: WorktreeId,
    /// The gitdir to create: `<common dir>/worktrees/<id>`.
    pub gitdir: PathBuf,
    /// The slot path the worktree is mounted at.
    pub slot_path: PathBuf,
    /// The upper directory, where the `.git` file goes.
    pub upper: PathBuf,
    /// HEAD.
    pub head: Head,
    /// The hook command: `hr_api::Config::hook_command`.
    pub hook_command: String,
    /// The owner of every file written, when the caller is root.
    pub owner: Option<(u32, u32)>,
}

impl GitDirSpec {
    /// The content of `config.worktree`.
    #[must_use]
    pub fn config_worktree(&self) -> String {
        format!("[core]\n\tfsmonitor = {}\n", self.hook_command)
    }

    /// The content of the `.git` file in the upper.
    #[must_use]
    pub fn dot_git(&self) -> String {
        format!("gitdir: {}\n", self.gitdir.display())
    }

    /// The content of the `gitdir` file.
    #[must_use]
    pub fn gitdir_file(&self) -> String {
        format!("{}\n", self.slot_path.join(".git").display())
    }
}

/// The names of the files of a gitdir that hyperrepo writes or reads.
/// They have this one home: no other module of the crate names a gitdir
/// file (the write-site lint of `hr-testkit` keeps it so).
mod file {
    pub(super) const HEAD: &str = "HEAD";
    pub(super) const COMMONDIR: &str = "commondir";
    pub(super) const GITDIR: &str = "gitdir";
    pub(super) const LOCKED: &str = "locked";
    pub(super) const CONFIG_WORKTREE: &str = "config.worktree";
    pub(super) const INDEX: &str = "index";
    pub(super) const DOT_GIT: &str = ".git";
}

/// The content of the `commondir` file: the gitdir is two levels below
/// the common dir.
const COMMONDIR_CONTENT: &str = "../..\n";

/// The branch the common dir's own HEAD names. The common dir is no
/// worktree, but stock git lists it as one and would refuse to check
/// out, anywhere else, the branch its HEAD names. A name nobody uses
/// keeps every real branch free [measured: git 2.53.0, 2026-11-19].
pub const COMMON_HEAD_BRANCH: &str = "hyperrepo-common-unborn";

/// Files and directories in a gitdir whose presence means a git
/// operation is in progress: a fork refuses then (decision
/// `fork-copies-the-upper`).
const IN_PROGRESS: &[&str] = &[
    "index.lock",
    "HEAD.lock",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
];

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> WorktreeError {
    let path = path.display().to_string();
    move |source| WorktreeError::Io { op, path, source }
}

/// The index file of a gitdir.
#[must_use]
pub fn index_path(gitdir: &Path) -> PathBuf {
    gitdir.join(file::INDEX)
}

/// The `.git` file of an upper.
#[must_use]
pub fn dot_git_path(upper: &Path) -> PathBuf {
    upper.join(file::DOT_GIT)
}

/// Give `path` to `owner`, without following a symlink.
pub(crate) fn give(path: &Path, owner: Option<(u32, u32)>) -> Result<(), WorktreeError> {
    match owner {
        Some((uid, gid)) => std::os::unix::fs::lchown(path, Some(uid), Some(gid))
            .map_err(io_error("change the owner of", path)),
        None => Ok(()),
    }
}

/// Write one small file and give it to the owner. No sync.
fn put(path: &Path, content: &str, owner: Option<(u32, u32)>) -> Result<(), WorktreeError> {
    std::fs::write(path, content).map_err(io_error("write", path))?;
    give(path, owner)
}

/// The files of a gitdir with their content, without the index.
fn gitdir_files(spec: &GitDirSpec) -> [(&'static str, String); 5] {
    [
        (file::HEAD, spec.head.file_content()),
        (file::COMMONDIR, COMMONDIR_CONTENT.to_owned()),
        (file::GITDIR, spec.gitdir_file()),
        (file::LOCKED, LOCKED_REASON.to_owned()),
        (file::CONFIG_WORKTREE, spec.config_worktree()),
    ]
}

/// Make `<common dir>/worktrees` if a prune of the last worktree removed
/// it, as stock git does.
fn ensure_worktrees_dir(spec: &GitDirSpec) -> Result<(), WorktreeError> {
    let Some(parent) = spec.gitdir.parent() else { return Ok(()) };
    match std::fs::create_dir(parent) {
        Ok(()) => give(parent, spec.owner),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(io_error("create", parent)(error)),
    }
}

/// Write the gitdir and the `.git` file: creation step 3. The index is
/// written separately (step 4). No sync.
///
/// The gitdir must not exist: an id is never used twice.
pub fn write_gitdir(spec: &GitDirSpec) -> Result<(), WorktreeError> {
    ensure_worktrees_dir(spec)?;
    std::fs::create_dir(&spec.gitdir).map_err(io_error("create", &spec.gitdir))?;
    give(&spec.gitdir, spec.owner)?;
    for (name, content) in gitdir_files(spec) {
        put(&spec.gitdir.join(name), &content, spec.owner)?;
    }
    put(&dot_git_path(&spec.upper), &spec.dot_git(), spec.owner)
}

/// Complete a gitdir that a crash during create, or a power loss after
/// it, left partial: every file of [`write_gitdir`] that is absent or
/// empty is written, and no other file is touched (attach, for a
/// worktree whose upper holds more than creation wrote). Returns the
/// names of the files written. The index is the caller's
/// (`template::rebuild_index`).
///
/// A HEAD that exists is git's and stays. A HEAD that is absent is
/// written as `spec.head`: the record's base, detached, which is where
/// creation put it.
pub fn repair_gitdir(spec: &GitDirSpec) -> Result<Vec<&'static str>, WorktreeError> {
    ensure_worktrees_dir(spec)?;
    match std::fs::create_dir(&spec.gitdir) {
        Ok(()) => give(&spec.gitdir, spec.owner)?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(io_error("create", &spec.gitdir)(error)),
    }
    let absent = |path: &Path| std::fs::metadata(path).map_or(true, |meta| meta.len() == 0);
    let mut written = Vec::new();
    for (name, content) in gitdir_files(spec) {
        let path = spec.gitdir.join(name);
        if absent(&path) {
            put(&path, &content, spec.owner)?;
            written.push(name);
        }
    }
    let dot_git = dot_git_path(&spec.upper);
    if absent(&dot_git) {
        put(&dot_git, &spec.dot_git(), spec.owner)?;
        written.push(file::DOT_GIT);
    }
    Ok(written)
}

/// Delete a gitdir that hyperrepo made and that was never live: the
/// rollback of a failed create, and the last resort of a reap whose
/// stock `git worktree prune` left the directory (its slot was taken
/// again, so git found a `.git` file at the recorded path). Absent is
/// success.
pub fn remove_gitdir(gitdir: &Path) -> Result<(), WorktreeError> {
    match std::fs::remove_dir_all(gitdir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error("remove", gitdir)(error)),
    }
}

/// Write the `gitdir` file of an unmounted worktree for another slot
/// path: a parked worktree comes back at the lowest free slot, and the
/// file must not go on naming a slot that another worktree may hold by
/// then. Stock git rewrites the same file when it finds a worktree
/// moved (`update_linked_gitdir` in git's `setup.c`); attach does it
/// before the mount, so that `git worktree list` is right from the
/// first moment.
pub fn set_slot_path(
    gitdir: &Path,
    slot_path: &Path,
    owner: Option<(u32, u32)>,
) -> Result<(), WorktreeError> {
    let content = format!("{}\n", slot_path.join(file::DOT_GIT).display());
    put(&gitdir.join(file::GITDIR), &content, owner)
}

/// The name of HEAD, for the arguments of stock git calls.
pub const HEAD_REF: &str = "HEAD";

/// The files of a gitdir that are absent or empty, by name: what
/// `hr doctor` reports and what attach repairs.
#[must_use]
pub fn missing_files(gitdir: &Path) -> Vec<&'static str> {
    [file::HEAD, file::COMMONDIR, file::GITDIR, file::LOCKED, file::CONFIG_WORKTREE, file::INDEX]
        .into_iter()
        .filter(|name| std::fs::metadata(gitdir.join(name)).map_or(true, |meta| meta.len() == 0))
        .collect()
}

/// The marker of a git operation in progress in a gitdir, if any: a
/// lock, a merge, a rebase, a cherry-pick, a revert or a bisect.
#[must_use]
pub fn operation_in_progress(gitdir: &Path) -> Option<&'static str> {
    IN_PROGRESS.iter().copied().find(|name| gitdir.join(name).symlink_metadata().is_ok())
}

/// The arguments of the stock git call that reads the commit of HEAD.
pub const REV_PARSE_HEAD: [&str; 3] = ["rev-parse", "--verify", "HEAD^{commit}"];

/// The arguments of the stock git call that reads what HEAD names: a
/// branch, or nothing with exit code 1 when HEAD is detached.
pub const SYMBOLIC_HEAD: [&str; 4] = ["symbolic-ref", "-q", "--short", "HEAD"];

/// The arguments of the stock git call behind "unpushed": it prints a
/// commit when HEAD is not reachable from any `refs/remotes/origin/*`.
pub const UNPUSHED: [&str; 6] = ["rev-list", "-n", "1", "HEAD", "--not", "--remotes=origin"];

/// Run one git command and require exit code 0.
fn git_ok(
    git: &dyn GitRunner,
    cwd: &Path,
    args: &[&str],
    run_as: Option<(u32, u32)>,
) -> Result<GitOutput, WorktreeError> {
    let output = git.run(&GitCall { cwd, args, env: &[], run_as })?;
    if output.success() {
        return Ok(output);
    }
    let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    stderr.truncate(stderr.floor_char_boundary(2_000));
    Err(GitError::Failed {
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        code: output.code,
        stderr,
    }
    .into())
}

/// The entries of `git config --list -z`: lower-cased keys with their
/// values, in file order. The effective value of a key is its last.
fn parse_config_list(listing: &[u8]) -> Vec<(String, String)> {
    listing
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let text = String::from_utf8_lossy(entry);
            match text.split_once('\n') {
                Some((key, value)) => (key.to_ascii_lowercase(), value.to_owned()),
                // A key without a value is git's short form of true.
                None => (text.to_ascii_lowercase(), "true".to_owned()),
            }
        })
        .collect()
}

/// The effective value of `key` in a parsed listing.
fn effective<'a>(entries: &'a [(String, String)], key: &str) -> Option<&'a str> {
    let key = key.to_ascii_lowercase();
    entries.iter().rev().find(|(name, _)| *name == key).map(|(_, value)| value.as_str())
}

/// Whether a configured value means the pinned one. Booleans compare by
/// meaning, everything else by text.
fn same_value(found: &str, pinned: &str) -> bool {
    let boolean = |text: &str| match text.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    };
    match (pinned, boolean(pinned)) {
        ("true" | "false", Some(wanted)) => boolean(found) == Some(wanted),
        _ => found == pinned,
    }
}

/// The value `remote.origin.url` must have for a mirror.
fn mirror_url(mirror: &Path) -> String {
    mirror.display().to_string()
}

/// Make the common dir of a volume if it does not exist: a real git
/// directory with the pinned configuration, an `objects/info/alternates`
/// that names the node mirror, and the remote [`REMOTE`] (`url` the
/// mirror, `pushurl` `push_url` when it is not empty, `fetch`
/// [`REMOTE_FETCH`]). Idempotent: an existing common dir gets the keys
/// that differ set again. Uses stock `git init` once and stock
/// `git config` for each key.
pub fn ensure_common_dir(
    common_dir: &Path,
    mirror: &Path,
    push_url: &str,
    git: &dyn GitRunner,
) -> Result<(), WorktreeError> {
    ensure_common_dir_as(common_dir, mirror, push_url, git, None)
}

/// [`ensure_common_dir`] for an agent that is root and a repository
/// that is not: the directory is given to `owner`, and stock git runs as
/// that owner, so that every file git makes there is the owner's.
pub fn ensure_common_dir_as(
    common_dir: &Path,
    mirror: &Path,
    push_url: &str,
    git: &dyn GitRunner,
    owner: Option<(u32, u32)>,
) -> Result<(), WorktreeError> {
    let fresh = !common_dir.join(file::HEAD).exists();
    if fresh {
        std::fs::create_dir_all(common_dir).map_err(io_error("create", common_dir))?;
        give(common_dir, owner)?;
        let branch = format!("--initial-branch={COMMON_HEAD_BRANCH}");
        git_ok(git, common_dir, &["init", "--quiet", "--bare", &branch, "."], owner)?;
    }

    let listed = git_ok(git, common_dir, &["config", "--local", "--list", "-z"], owner)?;
    let current = parse_config_list(&listed.stdout);
    let url = mirror_url(mirror);
    let mut wanted: Vec<(String, &str)> =
        PINNED_COMMON.iter().map(|(key, value)| ((*key).to_owned(), *value)).collect();
    wanted.push((format!("remote.{REMOTE}.url"), &url));
    wanted.push((format!("remote.{REMOTE}.fetch"), REMOTE_FETCH));
    if !push_url.is_empty() {
        wanted.push((format!("remote.{REMOTE}.pushurl"), push_url));
    }
    for (key, value) in &wanted {
        if effective(&current, key).is_none_or(|found| !same_value(found, value)) {
            git_ok(git, common_dir, &["config", "--local", key, value], owner)?;
        }
    }
    // `git init --bare` writes `core.bare`; with it every linked worktree
    // reports itself bare.
    for (key, _) in FORBIDDEN_COMMON {
        if fresh && *key == "core.bare" || effective(&current, key).is_some() {
            let output = git.run(&GitCall {
                cwd: common_dir,
                args: &["config", "--local", "--unset-all", key],
                env: &[],
                run_as: owner,
            })?;
            // Exit code 5: the key was not set.
            if !output.success() && output.code != Some(5) {
                return Err(GitError::Failed {
                    args: vec!["config".into(), "--unset-all".into(), (*key).to_owned()],
                    code: output.code,
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                }
                .into());
            }
        }
    }

    let info = common_dir.join("objects").join("info");
    std::fs::create_dir_all(&info).map_err(io_error("create", &info))?;
    let alternates = info.join("alternates");
    let content = format!("{}\n", mirror.join("objects").display());
    if std::fs::read(&alternates).ok().as_deref() != Some(content.as_bytes()) {
        put(&alternates, &content, owner)?;
    }
    Ok(())
}

/// Compare a worktree's effective configuration with the pinned lists
/// and the remote (`mirror` is what `remote.origin.url` must be).
/// Returns one line per difference. `hr doctor` runs it for every
/// worktree; the oracle runs `hr doctor` as its `audit` event, so the
/// oracle needs no knowledge of this list.
pub fn audit_config(
    worktree_root: &Path,
    mirror: &Path,
    git: &dyn GitRunner,
) -> Result<Vec<String>, WorktreeError> {
    audit_config_as(worktree_root, mirror, git, None)
}

/// [`audit_config`] with stock git run as the worktree's owner: git
/// refuses a repository that belongs to another user, root included.
pub fn audit_config_as(
    worktree_root: &Path,
    mirror: &Path,
    git: &dyn GitRunner,
    owner: Option<(u32, u32)>,
) -> Result<Vec<String>, WorktreeError> {
    // Without `git::NO_HOOK`: it would be listed as the value of the
    // key under audit, and `git config` loads no index, so it runs no
    // hook.
    let listed = git_ok(git, worktree_root, &["config", "--list", "-z"], owner)?;
    let entries = parse_config_list(&listed.stdout);
    let mut differences = Vec::new();
    for (key, pinned) in PINNED_COMMON {
        match effective(&entries, key) {
            Some(found) if same_value(found, pinned) => {}
            Some(found) => differences.push(format!("{key} is {found:?}, pinned {pinned:?}")),
            None => differences.push(format!("{key} is unset, pinned {pinned:?}")),
        }
    }
    for (key, reason) in FORBIDDEN_COMMON {
        if let Some(found) = effective(&entries, key) {
            differences.push(format!("{key} is set to {found:?}: {reason}"));
        }
    }
    match effective(&entries, WORKTREE_FSMONITOR_KEY) {
        Some(hook) if hook.contains("hr-fsmonitor --wt ") => {}
        Some(found) => differences
            .push(format!("{WORKTREE_FSMONITOR_KEY} is {found:?}, not the hyperrepo hook")),
        None => differences.push(format!("{WORKTREE_FSMONITOR_KEY} is unset")),
    }
    let url = mirror_url(mirror);
    let url_key = format!("remote.{REMOTE}.url");
    match effective(&entries, &url_key) {
        Some(found) if found == url => {}
        Some(found) => {
            differences.push(format!("{url_key} is {found:?}, the node mirror is {url:?}"));
        }
        None => differences.push(format!("{url_key} is unset, the node mirror is {url:?}")),
    }
    let fetch_key = format!("remote.{REMOTE}.fetch");
    if !entries.iter().any(|(key, value)| *key == fetch_key && value == REMOTE_FETCH) {
        differences.push(format!("{fetch_key} lacks {REMOTE_FETCH:?}"));
    }
    Ok(differences)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_contents_are_what_stock_git_reads() {
        let spec = GitDirSpec {
            worktree: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
            gitdir: "/vol/.hyperrepo/repo.git/worktrees/01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            slot_path: "/hr/wt/s007".into(),
            upper: "/vol/.hyperrepo/wt/01ARZ3NDEKTSV4RRFFQ69G5FAV/upper".into(),
            head: Head::Detached(Oid::from_bytes([0xab; 20])),
            hook_command: "/hr/bin/hr-fsmonitor --wt 01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            owner: None,
        };
        assert_eq!(spec.head.file_content(), format!("{}\n", "ab".repeat(20)));
        assert_eq!(Head::Branch("fix".into()).file_content(), "ref: refs/heads/fix\n");
        assert_eq!(spec.gitdir_file(), "/hr/wt/s007/.git\n");
        assert_eq!(
            spec.dot_git(),
            "gitdir: /vol/.hyperrepo/repo.git/worktrees/01ARZ3NDEKTSV4RRFFQ69G5FAV\n"
        );
        assert_eq!(
            spec.config_worktree(),
            "[core]\n\tfsmonitor = /hr/bin/hr-fsmonitor --wt 01ARZ3NDEKTSV4RRFFQ69G5FAV\n"
        );
    }

    #[test]
    fn pinned_and_forbidden_keys_do_not_overlap() {
        for (key, _) in PINNED_COMMON {
            assert!(FORBIDDEN_COMMON.iter().all(|(forbidden, _)| forbidden != key), "{key}");
        }
        assert!(PINNED_COMMON.contains(&("index.skipHash", "true")));
        assert!(PINNED_COMMON.contains(&("core.splitIndex", "false")));
    }
}
