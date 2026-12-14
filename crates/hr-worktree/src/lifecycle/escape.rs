//! The ways out that need no agent: find a record, eject, salvage.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use hr_api::control::WorktreeRef;
use hr_common::layout::VolumeLayout;
use hr_common::{WorktreeId, WorktreeState};

use super::io_error;
use crate::WorktreeError;
use crate::git::{GitCall, GitError, GitOutput, GitRunner, NO_HOOK};
use crate::gitdir;
use crate::mount::is_whiteout;
use crate::record::Record;
use crate::template;

/// The file in a salvage destination that lists the names the upper
/// deleted, one per line.
pub const SALVAGE_DELETED: &str = ".hr-salvage-deleted";

/// Pick the record a reference names. A name is that of the one live
/// worktree that has it, or else of the one other worktree that has it.
pub(super) fn pick(
    records: &[Record],
    slot_root: &Path,
    reference: &WorktreeRef,
) -> Result<Record, WorktreeError> {
    let unknown = |what: String| WorktreeError::Unknown(what);
    match reference {
        WorktreeRef::Id(id) => records
            .iter()
            .find(|record| record.id == *id)
            .cloned()
            .ok_or_else(|| unknown(id.to_string())),
        WorktreeRef::Name(name) => {
            let live = |record: &Record| {
                matches!(record.state, WorktreeState::Live | WorktreeState::Creating)
            };
            let named: Vec<&Record> =
                records.iter().filter(|record| record.name == *name).collect();
            let preferred: Vec<&Record> =
                named.iter().copied().filter(|record| live(record)).collect();
            match (preferred.as_slice(), named.as_slice()) {
                ([record], _) | ([], [record]) => Ok((*record).clone()),
                ([], []) => Err(unknown(name.clone())),
                _ => Err(unknown(format!("{name} (more than one has this name)"))),
            }
        }
        WorktreeRef::Path(path) => {
            // As given, and with symlinks resolved: a caller inside the
            // worktree names it by either.
            let resolved = std::fs::canonicalize(path).ok();
            let within = |root: &Path| {
                path.starts_with(root)
                    || resolved.as_ref().is_some_and(|real| real.starts_with(root))
            };
            records
                .iter()
                .find(|record| {
                    let slot = record
                        .slot
                        .filter(|_| record.state != WorktreeState::Removing)
                        .map(|slot| slot.path(slot_root));
                    slot.is_some_and(|slot| within(&slot))
                        || record.link.as_deref().is_some_and(within)
                })
                .cloned()
                .ok_or_else(|| unknown(path.display().to_string()))
        }
    }
}

/// Every readable record of a volume.
fn read_records(volume: &VolumeLayout) -> Result<Vec<Record>, WorktreeError> {
    let dir = volume.worktrees();
    let mut records = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(io_error("list", &dir))? {
        let entry = entry.map_err(io_error("list", &dir))?;
        let id = entry.file_name().to_str().and_then(|name| name.parse::<WorktreeId>().ok());
        let record = id
            .and_then(|id| std::fs::read(volume.record(id)).ok())
            .and_then(|bytes| Record::decode(&bytes).ok());
        records.extend(record);
    }
    records.sort_by_key(|record| record.id);
    Ok(records)
}

/// Find a worktree's record on a volume with no agent: by id, by name,
/// or by a path at or below its slot or its symlink. A scan of
/// `wt/*/record`; the agent's [`super::Lifecycle::find`] answers the same
/// question from memory.
pub fn find_record(
    volume: &VolumeLayout,
    slot_root: &Path,
    reference: &WorktreeRef,
) -> Result<Record, WorktreeError> {
    if let WorktreeRef::Id(id) = reference {
        // One file, and a damaged record says so.
        let path = volume.record(*id);
        return match std::fs::read(&path) {
            Ok(bytes) => Ok(Record::decode(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(WorktreeError::Unknown(id.to_string()))
            }
            Err(error) => Err(io_error("read", &path)(error)),
        };
    }
    pick(&read_records(volume)?, slot_root, reference)
}

/// Copy every file of a worktree's upper to `dest`, with no daemon, no
/// mount and no store: the last resort when nothing else runs
/// (INV-ESCAPE). Whiteouts are listed in `dest/.hr-salvage-deleted`.
/// Returns the number of files copied.
///
/// It needs no record: the upper is found by the id alone. Regular
/// files and symlinks are copied; a name the upper deleted is listed
/// with a trailing newline; other special files are skipped. `dest`
/// must be absent or an empty directory.
pub fn salvage(volume: &VolumeLayout, id: WorktreeId, dest: &Path) -> Result<u64, WorktreeError> {
    let upper = volume.upper(id);
    if !upper.is_dir() {
        return Err(WorktreeError::Unknown(id.to_string()));
    }
    std::fs::create_dir_all(dest).map_err(io_error("create", dest))?;
    if std::fs::read_dir(dest).map_err(io_error("list", dest))?.next().is_some() {
        return Err(WorktreeError::DestinationExists(dest.to_path_buf()));
    }
    let mut deleted = Vec::new();
    let copied = salvage_dir(&upper, dest, Path::new(""), &mut deleted)?;
    if !deleted.is_empty() {
        let list = dest.join(SALVAGE_DELETED);
        std::fs::write(&list, deleted).map_err(io_error("write", &list))?;
    }
    Ok(copied)
}

fn salvage_dir(
    from: &Path,
    to: &Path,
    relative: &Path,
    deleted: &mut Vec<u8>,
) -> Result<u64, WorktreeError> {
    let mut copied = 0;
    let mut entries: Vec<_> = std::fs::read_dir(from)
        .map_err(io_error("list", from))?
        .collect::<Result<_, _>>()
        .map_err(io_error("list", from))?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let (source, dest) = (entry.path(), to.join(entry.file_name()));
        let below = relative.join(entry.file_name());
        let meta = std::fs::symlink_metadata(&source).map_err(io_error("stat", &source))?;
        let kind = meta.file_type();
        if kind.is_dir() {
            std::fs::create_dir(&dest).map_err(io_error("create", &dest))?;
            copied += salvage_dir(&source, &dest, &below, deleted)?;
        } else if kind.is_symlink() {
            let target = std::fs::read_link(&source).map_err(io_error("read", &source))?;
            std::os::unix::fs::symlink(target, &dest).map_err(io_error("link", &dest))?;
            copied += 1;
        } else if kind.is_file() {
            // The root `.git` file names a gitdir on the volume: of no
            // use in a copy.
            if relative.as_os_str().is_empty() && below == *gitdir::dot_git_path(Path::new("")) {
                continue;
            }
            std::fs::copy(&source, &dest).map_err(io_error("copy", &source))?;
            copied += 1;
        } else if is_whiteout(&meta) {
            deleted.extend_from_slice(below.as_os_str().as_bytes());
            deleted.push(b'\n');
        }
    }
    Ok(copied)
}

/// Run stock git with the hook off and require exit code 0.
fn git_ok(git: &dyn GitRunner, cwd: &Path, args: &[&str]) -> Result<GitOutput, WorktreeError> {
    let mut all: Vec<&str> = NO_HOOK.to_vec();
    all.extend_from_slice(args);
    let output = git.run(&GitCall { cwd, args: &all, env: &[], run_as: None })?;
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

/// Copy one path of the mounted worktree to the same path below
/// `dest`: a file or a symlink as it is, a directory with everything
/// below it; a path the worktree does not have is removed from `dest`.
fn carry(worktree: &Path, dest: &Path, path: &Path) -> Result<(), WorktreeError> {
    let (source, target) = (worktree.join(path), dest.join(path));
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_dir() => {
            std::fs::remove_dir_all(&target).map_err(io_error("remove", &target))?;
        }
        Ok(_) => std::fs::remove_file(&target).map_err(io_error("remove", &target))?,
        Err(_) => {}
    }
    let Ok(meta) = std::fs::symlink_metadata(&source) else {
        // Gone from the worktree: so are the directories that held
        // nothing else.
        let mut gone = path.parent();
        while let Some(dir) = gone.filter(|dir| !dir.as_os_str().is_empty()) {
            if worktree.join(dir).symlink_metadata().is_ok()
                || std::fs::remove_dir(dest.join(dir)).is_err()
            {
                break;
            }
            gone = dir.parent();
        }
        return Ok(());
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(io_error("create", parent))?;
    }
    let kind = meta.file_type();
    if kind.is_dir() {
        std::fs::create_dir(&target).map_err(io_error("create", &target))?;
        for entry in std::fs::read_dir(&source).map_err(io_error("list", &source))? {
            let entry = entry.map_err(io_error("list", &source))?;
            carry(worktree, dest, &path.join(entry.file_name()))?;
        }
    } else if kind.is_symlink() {
        let link = std::fs::read_link(&source).map_err(io_error("read", &source))?;
        std::os::unix::fs::symlink(link, &target).map_err(io_error("link", &target))?;
    } else if kind.is_file() {
        std::fs::copy(&source, &target).map_err(io_error("copy", &source))?;
    }
    Ok(())
}

/// The paths of a `git status --porcelain=v2 -z` listing whose working
/// tree differs from the index, or that the index does not have:
/// changed, deleted, unmerged, untracked and ignored.
fn status_paths(listing: &[u8]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut fields = listing.split(|byte| *byte == 0).filter(|field| !field.is_empty());
    while let Some(field) = fields.next() {
        // The number of fields before the path, by the kind of line.
        let before = match field.first() {
            Some(b'1') => 8,
            Some(b'2') => {
                // The original path of a rename follows as a field of
                // its own; the index has it, the working tree may not.
                fields.next();
                9
            }
            Some(b'u') => 10,
            Some(b'?' | b'!') => 1,
            _ => continue,
        };
        let path = field.splitn(before + 1, |byte| *byte == b' ').nth(before);
        paths.extend(path.map(|path| PathBuf::from(OsStr::from_bytes(path))));
    }
    paths
}

/// Turn a mounted worktree into a plain checkout at `dest` with unchanged
/// status, by stock git (INV-ESCAPE).
///
/// A free function, like [`salvage`]: `hr eject` runs it in the caller's
/// own process, as the worktree's owner, with no agent. The way out must
/// work while the agent is down, and a root agent must not write a tree
/// to a path a caller names. It reads the record and the mounted
/// worktree, and writes only below `dest`, which must not exist.
///
/// How: stock `git clone --no-checkout` of the common dir (a local
/// clone, which keeps the alternates to the node mirror); HEAD set by
/// stock git to the worktree's commit, on a branch of the same name
/// when the worktree is on one; the worktree's index, copied; stock
/// `git checkout-index` of every entry; and, from the mounted
/// worktree, every path that stock `git status` there reports as
/// different from the index, untracked or ignored. Unchanged tracked
/// content comes from the object store, not from the mount.
pub fn eject(
    volume: &VolumeLayout,
    slot_root: &Path,
    git: &dyn GitRunner,
    id: WorktreeId,
    dest: &Path,
) -> Result<(), WorktreeError> {
    let record = find_record(volume, slot_root, &WorktreeRef::Id(id))?;
    let worktree = match (record.state, record.slot) {
        (WorktreeState::Live, Some(slot)) => slot.path(slot_root),
        (state, _) => return Err(WorktreeError::WrongState { id, state }),
    };
    if dest.symlink_metadata().is_ok() {
        return Err(WorktreeError::DestinationExists(dest.to_path_buf()));
    }
    let parent = dest.parent().filter(|parent| !parent.as_os_str().is_empty());
    let parent = parent.unwrap_or_else(|| Path::new("."));
    let text = |path: &Path| path.display().to_string();

    // The worktree as stock git sees it, hook off, nothing written.
    let head = git_ok(git, &worktree, &gitdir::REV_PARSE_HEAD)?;
    let commit = String::from_utf8_lossy(&head.stdout).trim().to_owned();
    let branch =
        git.run(&GitCall { cwd: &worktree, args: &gitdir::SYMBOLIC_HEAD, env: &[], run_as: None })?;
    let branch = branch
        .success()
        .then(|| String::from_utf8_lossy(&branch.stdout).trim().to_owned())
        .filter(|branch| !branch.is_empty());
    let status = git_ok(
        git,
        &worktree,
        &[
            "-c",
            "core.untrackedCache=false",
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--ignored=traditional",
        ],
    )?;
    let source_index = gitdir::index_path(&volume.gitdir(id));
    let index = std::fs::read(&source_index).map_err(io_error("read", &source_index))?;

    git_ok(
        git,
        parent,
        &["clone", "--quiet", "--no-checkout", &text(&volume.common_dir()), &text(dest)],
    )?;
    match &branch {
        Some(branch) => {
            let name = format!("refs/heads/{branch}");
            git_ok(git, dest, &["update-ref", &name, &commit])?;
            git_ok(git, dest, &["symbolic-ref", gitdir::HEAD_REF, &name])?;
        }
        None => {
            git_ok(git, dest, &["update-ref", "--no-deref", gitdir::HEAD_REF, &commit])?;
        }
    }
    template::write_index_file(&gitdir::index_path(&gitdir::dot_git_path(dest)), &index)?;
    git_ok(git, dest, &["checkout-index", "--all", "--force", "--index"])?;
    for path in status_paths(&status.stdout) {
        carry(&worktree, dest, &path)?;
    }
    Ok(())
}
