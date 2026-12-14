//! Copying a directory tree with what makes it an upper: modes, owners,
//! modification times, and the entries std cannot make.
//!
//! Used by the mounters for a fork's copy of an upper. It lives apart
//! from `mount` so that the module with the mount options does not also
//! write files (the write-site lint of `hr-testkit`).

use std::path::Path;

/// What a copy does with the entries std cannot make.
pub(crate) trait CopyHooks {
    /// Make at `to` what `from` is: neither a regular file, a symlink
    /// nor a directory.
    fn special(&self, from: &Path, to: &Path, meta: &std::fs::Metadata) -> std::io::Result<()>;

    /// A directory was made at `to` for `from`; carry over what a plain
    /// `mkdir` does not.
    fn directory(&self, from: &Path, to: &Path) -> std::io::Result<()>;
}

/// Hooks for a file system without overlay entries: a special file is
/// refused.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlainCopy;

impl CopyHooks for PlainCopy {
    fn special(&self, from: &Path, _to: &Path, _meta: &std::fs::Metadata) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("{} is a special file", from.display()),
        ))
    }

    fn directory(&self, _from: &Path, _to: &Path) -> std::io::Result<()> {
        Ok(())
    }
}

/// Copy the tree at `from` to `to`, which must not exist: modes, owners
/// and modification times included. Symlinks are copied as symlinks and
/// never followed. Returns the number of entries that are not
/// directories.
pub(crate) fn copy_tree(from: &Path, to: &Path, hooks: &dyn CopyHooks) -> std::io::Result<u64> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, lchown};
    // Keeping an owner that is not the caller's needs privilege; a
    // caller without it keeps its own, as `cp -a` does.
    let own = |path: &Path, meta: &std::fs::Metadata| match lchown(
        path,
        Some(meta.uid()),
        Some(meta.gid()),
    ) {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        other => other,
    };
    let meta = std::fs::symlink_metadata(from)?;
    std::fs::create_dir(to)?;
    hooks.directory(from, to)?;
    let mut copied = 0;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (source, dest) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copied += copy_tree(&source, &dest, hooks)?;
            continue;
        }
        let meta = std::fs::symlink_metadata(&source)?;
        if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&source)?, &dest)?;
        } else if kind.is_file() {
            std::fs::copy(&source, &dest)?;
            let times = std::fs::FileTimes::new().set_modified(meta.modified()?);
            std::fs::File::options().write(true).open(&dest)?.set_times(times)?;
        } else {
            hooks.special(&source, &dest, &meta)?;
        }
        own(&dest, &meta)?;
        copied += 1;
    }
    // Last, so that the entries made above do not move the directory's
    // own time.
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(meta.mode() & 0o7777))?;
    own(to, &meta)?;
    let times = std::fs::FileTimes::new().set_modified(meta.modified()?);
    std::fs::File::open(to)?.set_times(times)?;
    Ok(copied)
}
