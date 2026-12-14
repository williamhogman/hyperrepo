//! Applying file operations to a working tree.
//!
//! File operations use plain system calls, never git, because they stand for
//! what editors, build tools and agents do to a worktree. Both twins get the
//! same calls with the same relative paths.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::mmap::mmap_write;
use crate::ops::{Content, Op};

/// State a twin carries between steps.
#[derive(Debug, Default)]
pub struct FsState {
    /// The handles opened by `HandleOpen`.
    handles: BTreeMap<u8, File>,
    /// Paths that `HardLink` gave a second name, both names. Git can change
    /// the ctime of such an inode without recording it (see
    /// [`FsState::leave_second_of_linked_inodes`]).
    linked: BTreeSet<PathBuf>,
}

impl FsState {
    /// Slots that currently hold an open handle.
    #[must_use]
    pub fn open_slots(&self) -> Vec<u8> {
        self.handles.keys().copied().collect()
    }

    /// Wait until the clock has left the second of the newest change to any
    /// inode that still has more than one of the names this twin linked.
    ///
    /// Called before every git operation. When git removes or replaces one
    /// name of such an inode, the ctime of the inode changes, and with it the
    /// stat data of every other name, which git does not record. Whether the
    /// index entries of those names then still match would depend on the
    /// second the git command ran in. After this wait it never matches,
    /// whatever the clock says.
    pub(crate) fn leave_second_of_linked_inodes(&mut self) {
        let mut newest = None;
        self.linked.retain(|path| match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() && meta.nlink() > 1 => {
                newest = newest.max(Some(newest_stamp(&meta)));
                true
            }
            // Gone, replaced or down to one name: nothing left to protect.
            _ => false,
        });
        if let Some(second) = newest {
            wait_past(second);
        }
    }

    fn renamed(&mut self, from: &Path, to: &Path) {
        let moved: Vec<PathBuf> =
            self.linked.iter().filter(|p| p.starts_with(from)).cloned().collect();
        for old in moved {
            self.linked.remove(&old);
            if let Ok(rest) = old.strip_prefix(from) {
                // `join("")` would add a trailing separator.
                let new =
                    if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) };
                self.linked.insert(new);
            }
        }
    }
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_owned())
}

/// More symlinks than this in one path is a loop.
const MAX_LINKS_FOLLOWED: usize = 40;

enum Step {
    Name(OsString),
    Up,
}

/// The components of `rel` below a root, with every symlink in the parent
/// chain followed, or an error when the path would leave the root.
///
/// Replay files can be edited by hand, so a path must not be able to leave
/// the worktree or reach into the repository's own `.git`, neither by its
/// spelling nor through a symlink that an earlier operation or the
/// repository itself put in the way. The last component is never followed:
/// operations act on the name, as `lstat` does.
fn resolve_components(root: &Path, rel: &str) -> io::Result<Vec<OsString>> {
    if rel.is_empty() {
        return Err(invalid("empty path"));
    }
    let mut pending = VecDeque::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(name) => pending.push_back(Step::Name(name.to_owned())),
            _ => return Err(invalid("path must be relative without . or .. components")),
        }
    }
    let mut resolved: Vec<OsString> = Vec::new();
    let mut followed = 0;
    while let Some(step) = pending.pop_front() {
        let name = match step {
            Step::Up => {
                if resolved.pop().is_none() {
                    return Err(invalid("path leaves the worktree through a symlink"));
                }
                continue;
            }
            Step::Name(name) => name,
        };
        resolved.push(name);
        if pending.is_empty() {
            break;
        }
        let here: PathBuf = resolved.iter().collect();
        let Ok(target) = std::fs::read_link(root.join(here)) else {
            // Not a symlink, or not there yet: an ordinary component.
            continue;
        };
        followed += 1;
        if followed > MAX_LINKS_FOLLOWED {
            return Err(invalid("too many symlinks in path"));
        }
        // The link is replaced by its target, read relative to the
        // directory the link is in.
        resolved.pop();
        for comp in target.components().rev() {
            match comp {
                Component::Normal(name) => pending.push_front(Step::Name(name.to_owned())),
                Component::ParentDir => pending.push_front(Step::Up),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => {
                    return Err(invalid("path leaves the worktree through an absolute symlink"));
                }
            }
        }
    }
    // Case-insensitive, because the default macOS file system is.
    if resolved.first().is_some_and(|c| c.eq_ignore_ascii_case(".git")) {
        return Err(invalid("path inside .git"));
    }
    if resolved.is_empty() {
        return Err(invalid("path names the worktree root"));
    }
    Ok(resolved)
}

/// Join a relative operation path to the worktree root. See
/// [`resolve_components`] for what is refused.
pub fn resolve(root: &Path, rel: &str) -> io::Result<PathBuf> {
    let mut path = root.to_path_buf();
    path.extend(resolve_components(root, rel)?);
    Ok(path)
}

/// Where an operation path really is, relative to the root, as a string.
/// `None` when the path is refused or not UTF-8.
#[must_use]
pub fn resolve_relative(root: &Path, rel: &str) -> Option<String> {
    let components = resolve_components(root, rel).ok()?;
    let parts: Option<Vec<&str>> = components.iter().map(|c| c.to_str()).collect();
    Some(parts?.join("/"))
}

/// A symlink target an operation may create: relative, and not climbing
/// above the worktree from the directory the link is in. An absolute target
/// would name the twin's own root and differ between twins by construction;
/// a climbing one points outside the tree the oracle owns.
fn check_target(root: &Path, link: &Path, target: &str) -> io::Result<()> {
    let mut depth = link
        .parent()
        .and_then(|dir| dir.strip_prefix(root).ok())
        .map_or(0, |dir| dir.components().count());
    if target.is_empty() {
        return Err(invalid("empty symlink target"));
    }
    for comp in Path::new(target).components() {
        match comp {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| invalid("symlink target climbs above the worktree"))?;
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(invalid("symlink target is absolute"));
            }
        }
    }
    Ok(())
}

fn ensure_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) => std::fs::create_dir_all(parent),
        None => Ok(()),
    }
}

fn create_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    ensure_parent(path)?;
    let mut f = OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(bytes)
}

fn require_regular(path: &Path) -> io::Result<std::fs::Metadata> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_file() { Ok(meta) } else { Err(invalid("not a regular file")) }
}

fn require_symlink(path: &Path) -> io::Result<std::fs::Metadata> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() { Ok(meta) } else { Err(invalid("not a symlink")) }
}

/// The newer of ctime and mtime, in whole seconds.
fn newest_stamp(meta: &std::fs::Metadata) -> i64 {
    meta.ctime().max(meta.mtime())
}

/// Wait until the clock has left `second`.
fn wait_past(second: i64) {
    // Margin for file systems that stamp files from a coarse clock that can
    // lag the real-time clock by a tick.
    const MARGIN: Duration = Duration::from_millis(30);
    let Ok(second) = u64::try_from(second) else {
        return;
    };
    let target = UNIX_EPOCH + Duration::from_secs(second + 1) + MARGIN;
    // Bounded, so a file with a timestamp in the future cannot stall a run.
    for _ in 0..200 {
        match target.duration_since(SystemTime::now()) {
            Ok(remaining) if !remaining.is_zero() => {
                std::thread::sleep(remaining.min(Duration::from_millis(50)));
            }
            _ => return,
        }
    }
}

/// Wait until the clock has left the second of the inode's newest timestamp.
///
/// Stock git compares mtime and ctime with whole-second resolution in
/// default builds, and it records them in the index. Whether an index entry
/// still matches its file after a change therefore depends on whether the
/// change landed in the second git recorded, unless something else git looks
/// at changed too. Commands act on a mismatch without reading content
/// (`git diff-files` lists the path, `reset --hard` replaces the inode,
/// `reset --merge` refuses), so two plain twins, or two runs of one replay,
/// could differ by the clock alone.
///
/// The rule that removes this at the root: every operation that changes an
/// inode which stays visible afterwards (its content, its mode, its name, its
/// link count, or the name itself with a new inode behind it) first waits
/// here. The timestamps of every inode then grow by at least a second with
/// each change, and whether an index entry matches is a function of the
/// operation list: it matches exactly when nothing changed the inode since
/// git recorded it. The wait is at most a second and is paid only when one
/// inode is changed twice within a second.
pub(crate) fn leave_second_of(meta: &std::fs::Metadata) {
    wait_past(newest_stamp(meta));
}

/// The newest stamp among regular files below `dir` that have another name
/// somewhere: removing the tree changes the ctime of those inodes.
fn newest_linked_below(dir: &Path) -> Option<i64> {
    let mut newest = None;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };
    for entry in entries.flatten() {
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.file_type().is_dir() {
            newest = newest.max(newest_linked_below(&entry.path()));
        } else if meta.file_type().is_file() && meta.nlink() > 1 {
            newest = newest.max(Some(newest_stamp(&meta)));
        }
    }
    newest
}

fn rewrite_same_size(path: &Path, seed: u64, restore_mtime: bool) -> io::Result<()> {
    let meta = require_regular(path)?;
    let len = u32::try_from(meta.len()).map_err(|_| invalid("file too large to rewrite"))?;
    let old = std::fs::read(path)?;
    let mut new = Content::text(seed, len).bytes();
    if new == old {
        // The point of the operation is a content change at constant size.
        if let Some(first) = new.first_mut() {
            *first = if *first == b'#' { b'%' } else { b'#' };
        }
    }
    let previous_mtime = meta.modified()?;
    // With the old mtime back, ctime is all that tells git something
    // happened, so it has to land in a later second.
    leave_second_of(&meta);
    // No truncation and no replacement: same inode, same size.
    let f = OpenOptions::new().write(true).open(path)?;
    f.write_all_at(&new, 0)?;
    if restore_mtime {
        f.set_modified(previous_mtime)?;
    }
    Ok(())
}

fn rename(root: &Path, from: &str, to: &str, state: &mut FsState) -> io::Result<()> {
    let src = resolve(root, from)?;
    let dst = resolve(root, to)?;
    let meta = std::fs::symlink_metadata(&src)?;
    if !meta.file_type().is_dir() {
        // A rename changes the ctime of the inode it moves. A directory is
        // exempt: git records nothing about directories.
        leave_second_of(&meta);
    }
    if let Ok(replaced) = std::fs::symlink_metadata(&dst)
        && replaced.file_type().is_file()
        && replaced.nlink() > 1
    {
        // The replaced inode lives on under its other names.
        leave_second_of(&replaced);
    }
    ensure_parent(&dst)?;
    std::fs::rename(&src, &dst)?;
    state.renamed(&src, &dst);
    Ok(())
}

fn copy_preserve(root: &Path, src: &str, dst: &str) -> io::Result<()> {
    let s = resolve(root, src)?;
    let d = resolve(root, dst)?;
    let source = require_regular(&s)?;
    let bytes = std::fs::read(&s)?;
    let file = match std::fs::symlink_metadata(&d) {
        Ok(existing) => {
            if !existing.file_type().is_file() {
                return Err(invalid("not a regular file"));
            }
            leave_second_of(&existing);
            OpenOptions::new().write(true).truncate(true).open(&d)?
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            ensure_parent(&d)?;
            OpenOptions::new().write(true).create_new(true).open(&d)?
        }
        Err(err) => return Err(err),
    };
    file.write_all_at(&bytes, 0)?;
    let mode = if is_executable(&source) { 0o755 } else { 0o644 };
    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    file.set_modified(source.modified()?)
}

/// Apply one file operation under `root`. `Op::Git` and `Op::SubjectEvent`
/// are not file operations and are rejected here; the twin handles them.
#[allow(clippy::too_many_lines)]
pub fn apply_file_op(root: &Path, op: &Op, state: &mut FsState) -> io::Result<()> {
    match op {
        Op::Create { path, content } => create_new(&resolve(root, path)?, &content.bytes()),
        Op::WriteText { path, text } => {
            let p = resolve(root, path)?;
            match std::fs::symlink_metadata(&p) {
                Ok(meta) if meta.file_type().is_file() => leave_second_of(&meta),
                // Writing would follow a symlink out of the name it has.
                Ok(_) => return Err(invalid("not a regular file")),
                Err(err) if err.kind() == io::ErrorKind::NotFound => ensure_parent(&p)?,
                Err(err) => return Err(err),
            }
            std::fs::write(p, text)
        }
        Op::Overwrite { path, content } => {
            let p = resolve(root, path)?;
            leave_second_of(&require_regular(&p)?);
            let mut f = OpenOptions::new().write(true).truncate(true).open(p)?;
            f.write_all(&content.bytes())
        }
        Op::Append { path, content } => {
            let p = resolve(root, path)?;
            leave_second_of(&require_regular(&p)?);
            let mut f = OpenOptions::new().append(true).open(p)?;
            f.write_all(&content.bytes())
        }
        Op::Truncate { path, len } => {
            let p = resolve(root, path)?;
            leave_second_of(&require_regular(&p)?);
            OpenOptions::new().write(true).open(p)?.set_len(*len)
        }
        Op::RewriteSameSize { path, seed, restore_mtime } => {
            rewrite_same_size(&resolve(root, path)?, *seed, *restore_mtime)
        }
        Op::Delete { path } => {
            let p = resolve(root, path)?;
            let meta = std::fs::symlink_metadata(&p)?;
            if meta.file_type().is_file() && meta.nlink() > 1 {
                // The inode lives on under its other names, with a new ctime.
                leave_second_of(&meta);
            }
            std::fs::remove_file(p)
        }
        Op::RenameFile { from, to } | Op::RenameOver { from, to } | Op::RenameDir { from, to } => {
            rename(root, from, to, state)
        }
        Op::Mkdir { path } => std::fs::create_dir_all(resolve(root, path)?),
        Op::Rmdir { path } => std::fs::remove_dir(resolve(root, path)?),
        Op::Chmod { path, exec } => {
            let p = resolve(root, path)?;
            leave_second_of(&require_regular(&p)?);
            let mode = if *exec { 0o755 } else { 0o644 };
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
        }
        Op::Symlink { path, target } => {
            let p = resolve(root, path)?;
            check_target(root, &p, target)?;
            ensure_parent(&p)?;
            std::os::unix::fs::symlink(target, p)
        }
        Op::RetargetSymlink { path, target } => {
            let p = resolve(root, path)?;
            let meta = require_symlink(&p)?;
            check_target(root, &p, target)?;
            // The new link may get the inode number of the old one.
            leave_second_of(&meta);
            std::fs::remove_file(&p)?;
            std::os::unix::fs::symlink(target, p)
        }
        Op::ReplaceWithSymlink { path, target } => {
            let p = resolve(root, path)?;
            let meta = std::fs::symlink_metadata(&p)?;
            if meta.file_type().is_dir() {
                return Err(invalid("is a directory"));
            }
            check_target(root, &p, target)?;
            leave_second_of(&meta);
            std::fs::remove_file(&p)?;
            std::os::unix::fs::symlink(target, p)
        }
        Op::ReplaceWithFile { path, content } => {
            let p = resolve(root, path)?;
            leave_second_of(&require_symlink(&p)?);
            std::fs::remove_file(&p)?;
            create_new(&p, &content.bytes())
        }
        Op::FileToDir { path, child, content } => {
            let p = resolve(root, path)?;
            let meta = require_regular(&p)?;
            if meta.nlink() > 1 {
                leave_second_of(&meta);
            }
            std::fs::remove_file(&p)?;
            std::fs::create_dir(&p)?;
            create_new(&resolve(&p, child)?, &content.bytes())
        }
        Op::DirToFile { path, content } => {
            let p = resolve(root, path)?;
            let meta = std::fs::symlink_metadata(&p)?;
            if !meta.file_type().is_dir() {
                return Err(invalid("not a directory"));
            }
            // The file that takes the directory's place must be newer, in
            // whole seconds, than anything git recorded for this name before
            // it became a directory; the directory is at least that new.
            wait_past(newest_linked_below(&p).unwrap_or(i64::MIN).max(newest_stamp(&meta)));
            std::fs::remove_dir_all(&p)?;
            create_new(&p, &content.bytes())
        }
        Op::HardLink { src, dst } => {
            let s = resolve(root, src)?;
            let d = resolve(root, dst)?;
            // `link(2)` follows a symlink on some systems and not on others.
            leave_second_of(&require_regular(&s)?);
            ensure_parent(&d)?;
            std::fs::hard_link(&s, &d)?;
            state.linked.insert(s);
            state.linked.insert(d);
            Ok(())
        }
        Op::MmapWrite { path, offset, seed, len } => {
            let p = resolve(root, path)?;
            leave_second_of(&require_regular(&p)?);
            let f = OpenOptions::new().read(true).write(true).open(p)?;
            mmap_write(&f, *offset, &Content::text(*seed, *len).bytes())
        }
        Op::HandleOpen { slot, path } => {
            let p = resolve(root, path)?;
            require_regular(&p)?;
            let f = OpenOptions::new().read(true).write(true).open(p)?;
            state.handles.insert(*slot, f);
            Ok(())
        }
        Op::HandleWrite { slot, offset, seed, len } => {
            let f = state.handles.get(slot).ok_or_else(|| invalid("no open handle in slot"))?;
            // Clamp so the write never leaves a hole, whatever happened to
            // the file since the handle was opened.
            let meta = f.metadata()?;
            let at = (*offset).min(meta.len());
            leave_second_of(&meta);
            f.write_all_at(&Content::text(*seed, *len).bytes(), at)
        }
        Op::HandleClose { slot } => {
            state.handles.remove(slot).map(drop).ok_or_else(|| invalid("no open handle in slot"))
        }
        Op::Touch { path } => {
            let p = resolve(root, path)?;
            leave_second_of(&require_regular(&p)?);
            OpenOptions::new().write(true).open(p)?.set_modified(SystemTime::now())
        }
        Op::CopyPreserve { src, dst } => copy_preserve(root, src, dst),
        Op::Git(_) => Err(invalid("git operations are not file operations")),
        Op::SubjectEvent { .. } => Err(invalid("subject events are not file operations")),
    }
}

/// Refuse a work directory on a file system that would make the reference
/// twin unreliable.
///
/// Stock git decides "unchanged" from stat data. That is only sound when the
/// file system updates mtime on every kind of write, a write through a
/// shared mapping included. Some do not (tmpfs has not always). On such a
/// file system git's answer after a mapped write depends on whether the
/// entry happens to sit in git's racy window, which is a matter of timing,
/// and two plain twins could disagree. Checking once up front removes that
/// at the root instead of tolerating a flaky reference.
pub fn check_filesystem(dir: &Path) -> crate::error::Result<()> {
    use crate::error::{Error, IoContext};
    let probe = dir.join(format!(".hr-oracle-fs-probe-{}", std::process::id()));
    let result = (|| -> io::Result<bool> {
        std::fs::write(&probe, vec![b'.'; 4096])?;
        let past = SystemTime::now() - Duration::from_secs(86_400);
        let file = OpenOptions::new().read(true).write(true).open(&probe)?;
        file.set_modified(past)?;
        let before = file.metadata()?.modified()?;
        mmap_write(&file, 0, b"probe")?;
        drop(file);
        Ok(std::fs::metadata(&probe)?.modified()? != before)
    })();
    let _ = std::fs::remove_file(&probe);
    match result.ctx(|| format!("probe the file system of {}", dir.display()))? {
        true => Ok(()),
        false => Err(Error::Environment(format!(
            "the file system of {} does not update mtime on writes through a shared mapping; \
             stock git is not reliable there. Put the work directory (or TMPDIR) on ext4, xfs, \
             btrfs or APFS",
            dir.display()
        ))),
    }
}

/// How an io error is reported as an observation: the error number of the
/// system call and its portable kind, not the message, because messages
/// carry absolute paths. Both twins run on one system, so the numbers mean
/// the same in both, and two different errors never look alike.
#[must_use]
pub fn error_label(err: &io::Error) -> String {
    match err.raw_os_error() {
        Some(code) => format!("os error {code} ({:?})", err.kind()),
        // Raised by the oracle itself, with a fixed text and no path in it.
        None => format!("{:?}: {err}", err.kind()),
    }
}

/// Mode bits of a regular file that matter to git.
#[must_use]
pub fn is_executable(meta: &std::fs::Metadata) -> bool {
    meta.mode() & 0o111 != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmp::TempDir;

    fn tmp() -> TempDir {
        TempDir::new("hr-oracle-exec").unwrap()
    }

    #[test]
    fn the_test_file_system_is_fit_for_a_reference_twin() {
        let t = tmp();
        check_filesystem(t.path()).unwrap();
        assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 0, "probe file left behind");
    }

    #[test]
    fn paths_cannot_escape_the_root_by_their_spelling() {
        let root = Path::new("/r");
        assert!(resolve(root, "a/b").is_ok());
        assert!(resolve(root, "../x").is_err());
        assert!(resolve(root, "/etc/passwd").is_err());
        assert!(resolve(root, "a/../../x").is_err());
        assert!(resolve(root, "./a").is_err());
        assert!(resolve(root, ".git/config").is_err());
        assert!(resolve(root, ".GIT/config").is_err(), "the default macOS file system folds case");
        assert!(resolve(root, ".git").is_err());
        assert!(resolve(root, "").is_err());
        assert!(resolve(root, "sub/.git").is_ok());
        assert!(resolve(root, ".gitignore").is_ok());
    }

    /// The fence is not only lexical: a symlink in the parent chain is
    /// followed, and the path is refused when that leads out of the root or
    /// into `.git`.
    #[test]
    fn paths_cannot_escape_the_root_through_a_symlink() {
        let t = tmp();
        let root = t.path().join("wt");
        std::fs::create_dir_all(root.join("sub/deep")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let link = |target: &str, at: &str| std::os::unix::fs::symlink(target, root.join(at));
        link("..", "up").unwrap();
        link("..", "sub/up").unwrap();
        link("../..", "sub/deep/out").unwrap();
        link("/tmp", "abs").unwrap();
        link(".git", "g").unwrap();
        link("sub/up/sub", "round").unwrap();
        link("loop", "loop").unwrap();
        link("nowhere/yet", "dangling").unwrap();

        // Out of the root, at any depth and by an absolute target.
        assert!(resolve(&root, "up/escaped.txt").is_err());
        assert!(resolve(&root, "sub/up/up/escaped.txt").is_err());
        assert!(resolve(&root, "abs/escaped.txt").is_err());
        assert!(resolve(&root, "g/config").is_err());
        assert!(resolve(&root, "loop/x").is_err());
        // Inside the root, the real location comes back.
        assert_eq!(resolve(&root, "sub/up/x.txt").unwrap(), root.join("x.txt"));
        assert_eq!(resolve(&root, "sub/deep/out/y").unwrap(), root.join("y"));
        assert_eq!(resolve(&root, "round/deep/z").unwrap(), root.join("sub/deep/z"));
        assert_eq!(resolve(&root, "dangling/f").unwrap(), root.join("nowhere/yet/f"));
        assert_eq!(resolve_relative(&root, "round/deep/z").as_deref(), Some("sub/deep/z"));
        assert_eq!(resolve_relative(&root, "up/escaped.txt"), None);
        // The last component is the name itself, link or not.
        assert_eq!(resolve(&root, "up").unwrap(), root.join("up"));
        assert!(resolve(&root, "sub/up").is_ok());

        // And an operation through the escaping link does nothing.
        let mut st = FsState::default();
        let create = Op::Create { path: "up/escaped.txt".into(), content: Content::text(1, 8) };
        assert!(apply_file_op(&root, &create, &mut st).is_err());
        assert!(!t.path().join("escaped.txt").exists());
        let inside = Op::Create { path: "sub/up/inside.txt".into(), content: Content::text(1, 8) };
        apply_file_op(&root, &inside, &mut st).unwrap();
        assert!(root.join("inside.txt").is_file());
    }

    #[test]
    fn symlink_targets_stay_inside_the_root() {
        let t = tmp();
        let root = t.path().join("wt");
        std::fs::create_dir_all(root.join("d")).unwrap();
        let mut st = FsState::default();
        let mut link = |path: &str, target: &str| {
            apply_file_op(&root, &Op::Symlink { path: path.into(), target: target.into() }, &mut st)
        };
        link("d/ok", "..").unwrap();
        link("d/sibling", "../d/x").unwrap();
        link("missing", "nowhere").unwrap();
        assert!(link("top", "..").is_err());
        assert!(link("d/far", "../..").is_err());
        assert!(link("d/abs", "/etc").is_err());
        assert!(link("d/empty", "").is_err());
        assert!(
            !root.join("top").exists() && std::fs::symlink_metadata(root.join("d/far")).is_err()
        );
        // The same rule when a link is retargeted or replaces a file.
        let retarget = Op::RetargetSymlink { path: "missing".into(), target: "../x".into() };
        assert!(apply_file_op(&root, &retarget, &mut st).is_err());
        assert_eq!(std::fs::read_link(root.join("missing")).unwrap(), Path::new("nowhere"));
    }

    #[test]
    fn writes_do_not_follow_a_symlink_at_the_path_itself() {
        let t = tmp();
        let r = t.path();
        let mut st = FsState::default();
        std::fs::write(r.join("real"), b"real\n").unwrap();
        std::os::unix::fs::symlink("real", r.join("link")).unwrap();
        let cases = [
            Op::WriteText { path: "link".into(), text: "x".into() },
            Op::Overwrite { path: "link".into(), content: Content::text(1, 4) },
            Op::Append { path: "link".into(), content: Content::text(1, 4) },
            Op::Truncate { path: "link".into(), len: 0 },
            Op::Chmod { path: "link".into(), exec: true },
            Op::Touch { path: "link".into() },
            Op::HardLink { src: "link".into(), dst: "other".into() },
            Op::CopyPreserve { src: "real".into(), dst: "link".into() },
            Op::Create { path: "link".into(), content: Content::text(1, 4) },
        ];
        for op in cases {
            assert!(apply_file_op(r, &op, &mut st).is_err(), "{op:?}");
            assert_eq!(std::fs::read(r.join("real")).unwrap(), b"real\n", "{op:?}");
        }
    }

    #[test]
    fn create_overwrite_append_truncate() {
        let t = tmp();
        let mut st = FsState::default();
        let r = t.path();
        let c = Content::text(1, 40);
        apply_file_op(r, &Op::Create { path: "d/e/f.txt".into(), content: c.clone() }, &mut st)
            .unwrap();
        assert_eq!(std::fs::read(r.join("d/e/f.txt")).unwrap(), c.bytes());
        let again = apply_file_op(r, &Op::Create { path: "d/e/f.txt".into(), content: c }, &mut st);
        assert_eq!(again.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        let a = Content::text(2, 10);
        apply_file_op(r, &Op::Append { path: "d/e/f.txt".into(), content: a }, &mut st).unwrap();
        assert_eq!(std::fs::metadata(r.join("d/e/f.txt")).unwrap().len(), 50);
        apply_file_op(r, &Op::Truncate { path: "d/e/f.txt".into(), len: 7 }, &mut st).unwrap();
        assert_eq!(std::fs::metadata(r.join("d/e/f.txt")).unwrap().len(), 7);
    }

    #[test]
    fn same_size_rewrite_keeps_size_inode_and_optionally_mtime() {
        let t = tmp();
        let mut st = FsState::default();
        let r = t.path();
        let p = r.join("f");
        std::fs::write(&p, Content::text(1, 64).bytes()).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        File::options().write(true).open(&p).unwrap().set_modified(old).unwrap();
        let before = std::fs::metadata(&p).unwrap();
        let before_bytes = std::fs::read(&p).unwrap();
        let op = Op::RewriteSameSize { path: "f".into(), seed: 5, restore_mtime: true };
        apply_file_op(r, &op, &mut st).unwrap();
        let after = std::fs::metadata(&p).unwrap();
        assert_eq!(before.len(), after.len());
        assert_eq!(before.ino(), after.ino());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        assert_ne!(before.ctime(), after.ctime(), "ctime must leave its old second");
        assert_ne!(before_bytes, std::fs::read(&p).unwrap());
    }

    fn stamp(root: &Path, name: &str) -> i64 {
        newest_stamp(&std::fs::symlink_metadata(root.join(name)).unwrap())
    }

    /// The rule of [`leave_second_of`]: whatever an operation does to an
    /// inode that stays visible, the inode's timestamps end up in a later
    /// second than before. Operations that change timestamps and nothing
    /// else are the ones git would otherwise see or not by the clock.
    #[test]
    fn every_change_to_an_inode_leaves_its_second() {
        let t = tmp();
        let mut st = FsState::default();
        let r = t.path();
        std::fs::write(r.join("f"), b"same bytes\n").unwrap();
        std::fs::write(r.join("src"), b"same bytes\n").unwrap();
        apply_file_op(r, &Op::HandleOpen { slot: 0, path: "f".into() }, &mut st).unwrap();
        let cases: Vec<(&str, Op)> = vec![
            ("touch", Op::Touch { path: "f".into() }),
            ("hard link", Op::HardLink { src: "f".into(), dst: "g".into() }),
            ("delete of another name", Op::Delete { path: "g".into() }),
            ("chmod to the same mode", Op::Chmod { path: "f".into(), exec: false }),
            ("chmod +x", Op::Chmod { path: "f".into(), exec: true }),
            ("chmod -x", Op::Chmod { path: "f".into(), exec: false }),
            ("truncate to the same size", Op::Truncate { path: "f".into(), len: 11 }),
            (
                "write the same text",
                Op::WriteText { path: "f".into(), text: "same bytes\n".into() },
            ),
            ("append", Op::Append { path: "f".into(), content: Content::text(1, 4) }),
            ("truncate", Op::Truncate { path: "f".into(), len: 11 }),
            ("mapped write", Op::MmapWrite { path: "f".into(), offset: 0, seed: 3, len: 2 }),
            ("handle write", Op::HandleWrite { slot: 0, offset: 0, seed: 4, len: 2 }),
            ("overwrite", Op::Overwrite { path: "f".into(), content: Content::text(5, 11) }),
            (
                "same-size rewrite",
                Op::RewriteSameSize { path: "f".into(), seed: 6, restore_mtime: false },
            ),
            ("copy over it", Op::CopyPreserve { src: "src".into(), dst: "f".into() }),
        ];
        for (what, op) in cases {
            let before = stamp(r, "f");
            apply_file_op(r, &op, &mut st).unwrap();
            assert!(stamp(r, "f") > before, "{what} stayed within the second");
        }

        // A name that gets a new inode behind it.
        apply_file_op(r, &Op::Symlink { path: "l".into(), target: "f".into() }, &mut st).unwrap();
        let replacements: Vec<(&str, Op)> = vec![
            (
                "retarget to the same target",
                Op::RetargetSymlink { path: "l".into(), target: "f".into() },
            ),
            ("retarget", Op::RetargetSymlink { path: "l".into(), target: "src".into() }),
            (
                "link replaced by a file",
                Op::ReplaceWithFile { path: "l".into(), content: Content::text(1, 3) },
            ),
            (
                "file replaced by a link",
                Op::ReplaceWithSymlink { path: "l".into(), target: "f".into() },
            ),
            (
                "link replaced by a link",
                Op::ReplaceWithSymlink { path: "l".into(), target: "src".into() },
            ),
        ];
        for (what, op) in replacements {
            let before = stamp(r, "l");
            apply_file_op(r, &op, &mut st).unwrap();
            assert!(stamp(r, "l") > before, "{what} stayed within the second");
        }
    }

    /// Sequences that end where they started leave nothing but a new ctime.
    /// Each must land in a later second, or stock git would treat the index
    /// entry as up to date or not by the clock.
    #[test]
    fn round_trips_leave_the_second() {
        let t = tmp();
        let mut st = FsState::default();
        let r = t.path();
        let mut apply = |op: Op| apply_file_op(r, &op, &mut st).unwrap();

        std::fs::write(r.join("a"), b"content\n").unwrap();
        let before = stamp(r, "a");
        apply(Op::Chmod { path: "a".into(), exec: true });
        apply(Op::Chmod { path: "a".into(), exec: false });
        assert!(stamp(r, "a") > before, "chmod +x then chmod -x");

        std::fs::write(r.join("b"), b"content\n").unwrap();
        let before = stamp(r, "b");
        apply(Op::RenameFile { from: "b".into(), to: "b2".into() });
        apply(Op::RenameFile { from: "b2".into(), to: "b".into() });
        assert!(stamp(r, "b") > before, "rename away and back");

        std::fs::write(r.join("c"), b"content\n").unwrap();
        apply(Op::HardLink { src: "c".into(), dst: "c-link".into() });
        let before = stamp(r, "c");
        apply(Op::Delete { path: "c-link".into() });
        assert!(stamp(r, "c") > before, "delete of a hard link to the file");

        // The other name goes away with a directory, or under a rename.
        apply(Op::HardLink { src: "c".into(), dst: "d/in/c-link".into() });
        let before = stamp(r, "c");
        apply(Op::DirToFile { path: "d".into(), content: Content::text(1, 3) });
        assert!(stamp(r, "c") > before, "removal of a directory with a hard link in it");
        apply(Op::HardLink { src: "c".into(), dst: "c-link".into() });
        std::fs::write(r.join("e"), b"other\n").unwrap();
        let before = stamp(r, "c");
        apply(Op::RenameOver { from: "e".into(), to: "c-link".into() });
        assert!(stamp(r, "c") > before, "rename over a hard link to the file");

        // A path that becomes a directory and a file again.
        std::fs::write(r.join("p"), b"content\n").unwrap();
        let before = stamp(r, "p");
        apply(Op::FileToDir { path: "p".into(), child: "x".into(), content: Content::text(1, 3) });
        apply(Op::DirToFile { path: "p".into(), content: Content::text(2, 8) });
        assert!(stamp(r, "p") > before, "file to directory and back");
    }

    #[test]
    fn linked_inodes_are_tracked_across_renames() {
        let t = tmp();
        let mut st = FsState::default();
        let r = t.path();
        std::fs::create_dir(r.join("d")).unwrap();
        std::fs::write(r.join("d/f"), b"x").unwrap();
        let apply = |op: Op, st: &mut FsState| apply_file_op(r, &op, st).unwrap();
        apply(Op::HardLink { src: "d/f".into(), dst: "g".into() }, &mut st);
        apply(Op::RenameDir { from: "d".into(), to: "moved".into() }, &mut st);
        apply(Op::RenameFile { from: "g".into(), to: "h".into() }, &mut st);
        let linked: Vec<PathBuf> = st.linked.iter().cloned().collect();
        assert_eq!(linked, vec![r.join("h"), r.join("moved/f")]);

        // Before a git operation the clock leaves the second of the newest
        // change to such an inode.
        let before = stamp(r, "h");
        st.leave_second_of_linked_inodes();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert!(i64::try_from(now).unwrap() > before);
        assert_eq!(st.linked.len(), 2);

        // Down to one name, there is nothing left to wait for.
        std::fs::remove_file(r.join("h")).unwrap();
        st.leave_second_of_linked_inodes();
        assert!(st.linked.is_empty());
    }

    #[test]
    fn mmap_and_handle_writes_land_in_the_file() {
        let t = tmp();
        let mut st = FsState::default();
        let r = t.path();
        std::fs::write(r.join("f"), vec![b'.'; 100]).unwrap();
        apply_file_op(r, &Op::HandleOpen { slot: 0, path: "f".into() }, &mut st).unwrap();
        apply_file_op(r, &Op::MmapWrite { path: "f".into(), offset: 10, seed: 1, len: 8 }, &mut st)
            .unwrap();
        let bytes = std::fs::read(r.join("f")).unwrap();
        assert_eq!(bytes.len(), 100);
        assert_eq!(&bytes[10..18], &Content::text(1, 8).bytes()[..]);
        // The handle keeps working after the path is renamed away.
        apply_file_op(r, &Op::RenameFile { from: "f".into(), to: "g".into() }, &mut st).unwrap();
        apply_file_op(r, &Op::HandleWrite { slot: 0, offset: 0, seed: 2, len: 4 }, &mut st)
            .unwrap();
        assert_eq!(&std::fs::read(r.join("g")).unwrap()[..4], &Content::text(2, 4).bytes()[..]);
        assert_eq!(st.open_slots(), vec![0]);
        apply_file_op(r, &Op::HandleClose { slot: 0 }, &mut st).unwrap();
        assert!(apply_file_op(r, &Op::HandleClose { slot: 0 }, &mut st).is_err());
    }

    #[test]
    fn type_changes_and_links() {
        let t = tmp();
        let mut st = FsState::default();
        let r = t.path();
        let c = Content::text(1, 5);
        apply_file_op(r, &Op::Create { path: "a".into(), content: c.clone() }, &mut st).unwrap();
        let to_dir = Op::FileToDir { path: "a".into(), child: "in".into(), content: c.clone() };
        apply_file_op(r, &to_dir, &mut st).unwrap();
        assert!(r.join("a/in").is_file());
        apply_file_op(r, &Op::DirToFile { path: "a".into(), content: c.clone() }, &mut st).unwrap();
        assert!(r.join("a").is_file());
        apply_file_op(r, &Op::HardLink { src: "a".into(), dst: "b".into() }, &mut st).unwrap();
        assert_eq!(std::fs::metadata(r.join("a")).unwrap().nlink(), 2);
        apply_file_op(r, &Op::Symlink { path: "l".into(), target: "a".into() }, &mut st).unwrap();
        let retarget = Op::RetargetSymlink { path: "l".into(), target: "nowhere".into() };
        apply_file_op(r, &retarget, &mut st).unwrap();
        assert_eq!(std::fs::read_link(r.join("l")).unwrap(), Path::new("nowhere"));
        apply_file_op(r, &Op::Chmod { path: "a".into(), exec: true }, &mut st).unwrap();
        assert!(is_executable(&std::fs::metadata(r.join("a")).unwrap()));

        // A file becomes a symlink and a symlink a file, at the same path.
        let to_link = Op::ReplaceWithSymlink { path: "b".into(), target: "a".into() };
        apply_file_op(r, &to_link, &mut st).unwrap();
        assert_eq!(std::fs::read_link(r.join("b")).unwrap(), Path::new("a"));
        let to_file = Op::ReplaceWithFile { path: "b".into(), content: c.clone() };
        apply_file_op(r, &to_file, &mut st).unwrap();
        assert!(std::fs::symlink_metadata(r.join("b")).unwrap().file_type().is_file());
        assert!(apply_file_op(r, &to_file, &mut st).is_err(), "only a symlink is replaced");
        std::fs::create_dir(r.join("dir")).unwrap();
        let dir_to_link = Op::ReplaceWithSymlink { path: "dir".into(), target: "a".into() };
        assert!(apply_file_op(r, &dir_to_link, &mut st).is_err());

        // A directory renamed onto an empty one, and a symlink renamed.
        std::fs::create_dir(r.join("empty")).unwrap();
        std::fs::write(r.join("dir/x"), b"x").unwrap();
        let onto = Op::RenameDir { from: "dir".into(), to: "empty".into() };
        apply_file_op(r, &onto, &mut st).unwrap();
        assert!(r.join("empty/x").is_file() && !r.join("dir").exists());
        let link_away = Op::RenameFile { from: "l".into(), to: "empty/l2".into() };
        apply_file_op(r, &link_away, &mut st).unwrap();
        assert_eq!(std::fs::read_link(r.join("empty/l2")).unwrap(), Path::new("nowhere"));
    }

    #[test]
    fn copy_preserve_carries_content_mode_and_mtime() {
        let t = tmp();
        let mut st = FsState::default();
        let r = t.path();
        std::fs::write(r.join("src"), b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(r.join("src"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let old = SystemTime::now() - Duration::from_secs(7200);
        File::options().write(true).open(r.join("src")).unwrap().set_modified(old).unwrap();
        std::fs::write(r.join("dst"), b"something else, longer\n").unwrap();
        let inode = std::fs::metadata(r.join("dst")).unwrap().ino();

        for dst in ["dst", "new/dir/copy"] {
            let op = Op::CopyPreserve { src: "src".into(), dst: dst.into() };
            apply_file_op(r, &op, &mut st).unwrap();
            let meta = std::fs::metadata(r.join(dst)).unwrap();
            assert_eq!(std::fs::read(r.join(dst)).unwrap(), b"#!/bin/sh\n");
            assert!(is_executable(&meta));
            assert_eq!(
                meta.modified().unwrap(),
                std::fs::metadata(r.join("src")).unwrap().modified().unwrap()
            );
        }
        assert_eq!(std::fs::metadata(r.join("dst")).unwrap().ino(), inode, "rewritten in place");
    }

    #[test]
    fn error_labels_tell_errors_apart_without_paths() {
        let t = tmp();
        let mut st = FsState::default();
        let r = t.path();
        std::fs::write(r.join("f"), b"x").unwrap();
        let label = |op: Op, st: &mut FsState| error_label(&apply_file_op(r, &op, st).unwrap_err());
        let missing = label(Op::Delete { path: "nope".into() }, &mut st);
        let not_dir = label(Op::Delete { path: "f/x".into() }, &mut st);
        let ours = label(Op::Chmod { path: "..".into(), exec: true }, &mut st);
        assert!(missing.starts_with("os error ") && missing.ends_with("(NotFound)"), "{missing}");
        assert!(not_dir.starts_with("os error "), "{not_dir}");
        // Two errors the portable kind may lump together still differ.
        assert_ne!(missing, not_dir);
        assert_eq!(ours, "InvalidInput: path must be relative without . or .. components");
        for text in [&missing, &not_dir, &ours] {
            assert!(!text.contains(&*r.to_string_lossy()), "{text}");
        }
    }
}
