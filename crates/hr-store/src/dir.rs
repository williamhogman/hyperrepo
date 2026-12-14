//! The directory of one store: file names, the writer lock, and the one
//! way a file becomes visible.
//!
//! A file is written under a temporary name, synced, and renamed to its
//! final name; then the directory is synced. A reader therefore sees a
//! file with a final name only when it is complete, and a crash leaves
//! either the complete file or a temporary one that the next writer
//! removes. Final names are a zero-padded number and an extension, so a
//! directory listing sorts in creation order.
//!
//! Everything that can fail for a reason of this process (writing the
//! file, syncing it, opening and mapping it) happens before the rename.
//! After the rename only the directory sync is left, on a descriptor the
//! writer has held since it opened the store: nothing is opened for it,
//! so a process that is out of descriptors can still make it. If it
//! fails, the writer cannot know what the directory holds on disk, and it
//! refuses every further write ([`StoreError::Unsynced`]) until the store
//! is opened again.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use crate::error::StoreError;
use crate::listing;

/// Prefix of every temporary file. Nothing with this prefix is ever read.
const TMP_PREFIX: &str = "tmp-";

/// Suffix a damaged file gets when a writer sets it aside.
const DAMAGED_SUFFIX: &str = ".damaged";

/// Name of the lock file a writer holds for as long as the store is open.
const LOCK_NAME: &str = "LOCK";

/// How long an open keeps trying for the writer lock before it reports
/// the store as locked, and how often it tries. See `open_writer`.
const LOCK_PATIENCE: Duration = Duration::from_millis(200);
const LOCK_RETRY_EVERY: Duration = Duration::from_millis(2);

/// Digits in a file number: every `u32` fits.
const NUMBER_DIGITS: usize = 10;

/// What opening a store found and did about it. Every fallback is visible
/// (R-ENG-FAIL-CLOSED): the caller logs and counts these.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Temporary files. For a writer they are writes that never
    /// completed, and it removes them. A read-only open lists and ignores
    /// them; beside a live writer they can also be that writer's batches
    /// and compactions in progress.
    pub incomplete: Vec<PathBuf>,
    /// Files with a final name that failed validation, with the reason.
    /// A complete write never produces one, so this is damage. A writer
    /// renames them to `<name>.damaged`; a read-only open ignores them.
    /// Ids that were only in such a file are reported as missing.
    pub damaged: Vec<(PathBuf, &'static str)>,
    /// Intact files that are of no use: an index run that a newer one
    /// replaced (a compaction crashed before it could remove it), or one
    /// that names a segment that no longer exists. A writer removes them;
    /// a read-only open ignores them. Nothing is lost with them: an index
    /// run holds only what the segments hold.
    pub obsolete: Vec<PathBuf>,
}

impl Recovery {
    /// True when the open found nothing to report.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.incomplete.is_empty() && self.damaged.is_empty() && self.obsolete.is_empty()
    }
}

/// A step of publishing that a unit test makes fail once, the way a disk
/// that is full or failing would.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    /// The rename of a complete file to its final name.
    Rename,
    /// The sync of the directory after a rename.
    SyncDirectory,
}

/// One directory entry that concerns the store.
#[derive(Debug)]
pub(crate) enum Listed {
    /// A file with a final name: its number and extension.
    Final(u32, String),
    /// A temporary file.
    Tmp(PathBuf),
}

/// An open store directory.
#[derive(Debug)]
pub(crate) struct StoreDir {
    path: PathBuf,
    /// The lock file, held exclusively by a writer. `None` when read-only.
    lock: Option<File>,
    /// The directory itself, opened once by a writer and kept for every
    /// directory sync: a sync after a rename must not need a descriptor
    /// the process may not get. `None` when read-only.
    handle: Option<File>,
    /// The number the next published file gets.
    next_number: AtomicU32,
    /// Makes temporary names unique within this process.
    next_tmp: AtomicU64,
    /// Set when a directory sync failed. A rename came before it, so the
    /// directory may or may not hold that file after a crash, and this
    /// writer does not have it in its snapshot: it stops writing.
    unsynced: AtomicBool,
    /// The step the next call of it fails at. Tests only.
    #[cfg(test)]
    fault: std::sync::Mutex<Option<Fault>>,
}

impl StoreDir {
    /// Opens `path` for writing: creates it if needed and takes the
    /// exclusive lock, so that two writers can never interleave.
    pub(crate) fn open_writer(path: &Path) -> Result<StoreDir, StoreError> {
        create_dir_durable(path).map_err(StoreError::io("create directory", path))?;
        let handle = File::open(path).map_err(StoreError::io("open directory", path))?;
        let lock_path = path.join(LOCK_NAME);
        let lock = match OpenOptions::new().create_new(true).read(true).write(true).open(&lock_path)
        {
            Ok(lock) => {
                // A new name in the store directory: made durable like
                // every other, so that the first open leaves nothing a
                // crash can take back.
                handle.sync_all().map_err(StoreError::io("sync directory", path))?;
                lock
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .map_err(StoreError::io("open lock file", &lock_path))?,
            Err(source) => {
                return Err(StoreError::Io { op: "create lock file", path: lock_path, source });
            }
        };
        // The lock belongs to the open file, and a child process holds a
        // copy of every open file of its parent from the moment it is
        // created until it has started its program. So a store that this
        // process closed a moment ago can still look locked because
        // another thread is starting a child (ingest runs stock git).
        // That passes within microseconds; a second writer does not. The
        // lock is therefore tried for a short, bounded time before the
        // store is called locked.
        let mut waited = Duration::ZERO;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if waited < LOCK_PATIENCE => {
                    std::thread::sleep(LOCK_RETRY_EVERY);
                    waited += LOCK_RETRY_EVERY;
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(StoreError::Locked { path: path.to_owned() });
                }
                Err(TryLockError::Error(source)) => {
                    return Err(StoreError::Io { op: "lock", path: lock_path, source });
                }
            }
        }
        // The lock file remembers the highest number of a file that an
        // earlier writer removed while no higher one existed; see
        // `remove_obsolete`. Anything else in it is no number.
        let mut taken = [0u8; NUMBER_DIGITS];
        let taken = lock
            .read_exact_at(&mut taken, 0)
            .ok()
            .filter(|()| taken.iter().all(u8::is_ascii_digit))
            .and_then(|()| std::str::from_utf8(&taken).ok()?.parse::<u32>().ok());
        let dir = StoreDir {
            path: path.to_owned(),
            lock: Some(lock),
            handle: Some(handle),
            next_number: AtomicU32::new(1),
            next_tmp: AtomicU64::new(0),
            unsynced: AtomicBool::new(false),
            #[cfg(test)]
            fault: std::sync::Mutex::new(None),
        };
        if let Some(taken) = taken {
            dir.seen_number(taken);
        }
        Ok(dir)
    }

    /// Opens `path` for reading only. Takes no lock and changes nothing.
    pub(crate) fn open_reader(path: &Path) -> StoreDir {
        StoreDir {
            path: path.to_owned(),
            lock: None,
            handle: None,
            next_number: AtomicU32::new(1),
            next_tmp: AtomicU64::new(0),
            unsynced: AtomicBool::new(false),
            #[cfg(test)]
            fault: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn is_writer(&self) -> bool {
        self.lock.is_some()
    }

    /// Fails with [`StoreError::ReadOnly`] unless opened for writing, and
    /// with [`StoreError::Unsynced`] once a directory sync has failed.
    pub(crate) fn require_writer(&self) -> Result<(), StoreError> {
        if !self.is_writer() {
            return Err(StoreError::ReadOnly { path: self.path.clone() });
        }
        if self.unsynced.load(Ordering::Acquire) {
            return Err(StoreError::Unsynced { path: self.path.clone() });
        }
        Ok(())
    }

    /// Makes the next call of the step `fault` fail. Tests only.
    #[cfg(test)]
    pub(crate) fn fail_next(&self, fault: Fault) {
        *self.fault.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fault);
    }

    /// The error of an injected fault, if this step is the one to fail.
    #[cfg(test)]
    fn injected(&self, step: Fault) -> io::Result<()> {
        let mut fault = self.fault.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *fault == Some(step) {
            *fault = None;
            return Err(io::Error::other("fault injected by a test"));
        }
        Ok(())
    }

    /// Lists the files that concern the store. Unknown names are left
    /// alone: the directory may hold files of a later version's making.
    ///
    /// The names are the directory's content at one moment where the
    /// file system allows it (`crate::listing`): a reader beside a
    /// compacting writer must not get a listing that lacks both a new
    /// file and the files it replaced.
    ///
    /// Every name that starts with a file number counts toward the next
    /// number, whatever follows it: a file set aside as
    /// `<number>.<ext>.damaged` keeps its number taken, so that no later
    /// file is published under a number a reader may still have open.
    pub(crate) fn list(&self) -> Result<Vec<Listed>, StoreError> {
        let mut listed = Vec::new();
        let names = listing::list(&self.path).map_err(StoreError::io("list", &self.path))?;
        for name in names {
            let Ok(name) = name.into_string() else { continue };
            if name.starts_with(TMP_PREFIX) {
                listed.push(Listed::Tmp(self.path.join(&name)));
                continue;
            }
            if let Some(number) = leading_number(&name) {
                self.seen_number(number);
            }
            if let Some((number, extension)) = parse_final_name(&name) {
                listed.push(Listed::Final(number, extension.to_owned()));
            }
        }
        Ok(listed)
    }

    /// The path of the file with this number and extension.
    pub(crate) fn final_path(&self, number: u32, extension: &str) -> PathBuf {
        self.path.join(format!("{number:0NUMBER_DIGITS$}.{extension}"))
    }

    /// A fresh temporary path in this directory.
    pub(crate) fn tmp_path(&self, extension: &str) -> PathBuf {
        let serial = self.next_tmp.fetch_add(1, Ordering::Relaxed);
        self.path.join(format!("{TMP_PREFIX}{}-{serial}.{extension}", std::process::id()))
    }

    /// Makes sure no later file gets a number at or below `number`.
    pub(crate) fn seen_number(&self, number: u32) {
        self.next_number.fetch_max(number.saturating_add(1), Ordering::Relaxed);
    }

    /// Reserves the next file number. Numbers are never reused, so a
    /// reserved number that ends up unused is only a gap.
    pub(crate) fn reserve_number(&self) -> Result<u32, StoreError> {
        let number = self.next_number.fetch_add(1, Ordering::Relaxed);
        if number == u32::MAX {
            // Stay exhausted instead of wrapping to numbers already used.
            self.next_number.store(u32::MAX, Ordering::Relaxed);
            return Err(StoreError::NumbersExhausted { path: self.path.clone() });
        }
        Ok(number)
    }

    /// Gives a complete, synced temporary file its final name. The rename
    /// is durable only after [`StoreDir::sync`].
    pub(crate) fn publish(&self, tmp: &Path, to: &Path) -> Result<(), StoreError> {
        #[cfg(test)]
        self.injected(Fault::Rename).map_err(StoreError::io("rename into place", tmp))?;
        fs::rename(tmp, to).map_err(StoreError::io("rename into place", tmp))
    }

    /// Syncs the directory, so that the renames before it survive a crash.
    ///
    /// A failure here leaves a file under its final name that is not known
    /// to be durable and that the caller will not install. From then on
    /// this writer refuses to write ([`StoreDir::require_writer`]): it
    /// would otherwise acknowledge later batches into a directory it
    /// cannot vouch for, and compare new tree records with a snapshot that
    /// lacks a run the directory holds. The next open reads the directory
    /// and starts from what is there.
    pub(crate) fn sync(&self) -> Result<(), StoreError> {
        let sync = || {
            #[cfg(test)]
            self.injected(Fault::SyncDirectory)?;
            match &self.handle {
                Some(dir) => dir.sync_all(),
                // Only a writer publishes, and a writer holds the handle.
                None => Err(io::Error::other("the store is not open for writing")),
            }
        };
        sync().map_err(|source| {
            self.unsynced.store(true, Ordering::Release);
            StoreError::Io { op: "sync directory", path: self.path.clone(), source }
        })
    }

    /// Removes a file that is no longer needed. A file already gone is
    /// fine: a crashed predecessor may have removed it.
    pub(crate) fn remove(&self, path: &Path) -> Result<(), StoreError> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                Err(StoreError::Io { op: "remove", path: path.to_owned(), source: error })
            }
        }
    }

    /// Removes intact files with final names that are of no use: index
    /// runs that a newer one replaced, or over a segment that is gone.
    /// Call after [`StoreDir::list`].
    ///
    /// The next writer counts from the names it finds. If one of the
    /// files carries the highest number of the directory, that number
    /// would be given to a new file once the name is gone, and a number
    /// is never given twice. So the number is first written into the lock
    /// file and synced: ten digits and a newline, which `open_writer`
    /// reads. A crash between that and the removal leaves the file, which
    /// the next open finds of no use again.
    pub(crate) fn remove_obsolete(&self, paths: &[PathBuf]) -> Result<(), StoreError> {
        let next = self.next_number.load(Ordering::Relaxed);
        let highest = next.saturating_sub(1);
        let carries_highest = paths.iter().any(|path| {
            path.file_name().and_then(|name| name.to_str()).and_then(leading_number)
                == Some(highest)
        });
        if let (true, Some(lock)) = (carries_highest, &self.lock) {
            let taken = format!("{highest:0NUMBER_DIGITS$}\n");
            lock.write_all_at(taken.as_bytes(), 0)
                .and_then(|()| lock.sync_all())
                .map_err(StoreError::io("write lock file", &self.path.join(LOCK_NAME)))?;
        }
        paths.iter().try_for_each(|path| self.remove(path))
    }

    /// Sets a damaged file aside under a name no reader looks at, so the
    /// damage is reported once and the bytes stay available for diagnosis.
    ///
    /// Numbers are never reused, so the name is free; should a file of
    /// that name exist all the same, it is kept and this one gets a
    /// counter after the suffix.
    pub(crate) fn set_aside(&self, path: &Path) -> Result<(), StoreError> {
        let mut name = path.as_os_str().to_owned();
        name.push(DAMAGED_SUFFIX);
        let mut target = PathBuf::from(&name);
        let mut attempt = 0u32;
        while target.symlink_metadata().is_ok() {
            attempt += 1;
            let mut numbered = name.clone();
            numbered.push(format!(".{attempt}"));
            target = PathBuf::from(numbered);
        }
        fs::rename(path, target).map_err(StoreError::io("set aside", path))
    }
}

/// Creates `path` and every missing directory above it, and makes each
/// new directory durable: a directory exists after a crash only once its
/// parent has been synced, and a store that acknowledges batches must not
/// sit in a directory a power loss can remove. Does nothing for a
/// directory that exists.
fn create_dir_durable(path: &Path) -> io::Result<()> {
    let parent_of = |dir: &Path| match dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_owned(),
        // A relative single name, or a root: its parent is where we are.
        _ => PathBuf::from("."),
    };
    // The directories to make, deepest first.
    let mut missing: Vec<&Path> = Vec::new();
    let mut at = path;
    loop {
        match fs::metadata(at) {
            Ok(found) if found.is_dir() => break,
            Ok(_) => return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing.push(at),
            Err(error) => return Err(error),
        }
        match at.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => at = parent,
            _ => break,
        }
    }
    for dir in missing.into_iter().rev() {
        match fs::create_dir(dir) {
            Ok(()) => {}
            // Another process made it in the meantime; it is synced below
            // all the same, which costs little and assumes nothing.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        File::open(parent_of(dir))?.sync_all()?;
    }
    Ok(())
}

/// The file number a name starts with: ten digits and a dot, whatever
/// follows. `0000000042.run.damaged` is 42.
fn leading_number(name: &str) -> Option<u32> {
    let (digits, _) = name.split_once('.')?;
    if digits.len() != NUMBER_DIGITS || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Splits `0000000042.ext` into `(42, "ext")`. Anything else is not a
/// store file.
fn parse_final_name(name: &str) -> Option<(u32, &str)> {
    let number = leading_number(name)?;
    let (_, extension) = name.split_once('.')?;
    if extension.is_empty() || extension.contains('.') {
        return None;
    }
    Some((number, extension))
}

/// Which file a name led to when it was opened: device and inode number.
/// A reader that keeps files open across a refresh compares it, so that a
/// name which now leads to another file is opened again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileId {
    dev: u64,
    ino: u64,
}

impl FileId {
    /// The identity of the file `path` names now, or `None` if it cannot
    /// be read (it is gone, for example).
    pub(crate) fn of_path(path: &Path) -> Option<FileId> {
        fs::metadata(path).ok().map(|found| FileId { dev: found.dev(), ino: found.ino() })
    }
}

/// Opens a file for reading and returns it with its length and identity.
pub(crate) fn open_with_len(path: &Path) -> io::Result<(File, u64, FileId)> {
    let file = File::open(path)?;
    let found = file.metadata()?;
    Ok((file, found.len(), FileId { dev: found.dev(), ino: found.ino() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_names_round_trip() {
        assert_eq!(parse_final_name("0000000042.run"), Some((42, "run")));
        assert_eq!(parse_final_name("4294967295.seg"), Some((u32::MAX, "seg")));
        for bad in [
            "42.run",
            "0000000042",
            "0000000042.",
            "0000000042.run.damaged",
            "000000004x.run",
            "9999999999.run",
            "tmp-1-2.run",
            "LOCK",
        ] {
            assert_eq!(parse_final_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn any_name_that_starts_with_a_number_keeps_the_number_taken() {
        assert_eq!(leading_number("0000000042.run"), Some(42));
        assert_eq!(leading_number("0000000042.run.damaged"), Some(42));
        assert_eq!(leading_number("0000000042.seg.damaged.3"), Some(42));
        assert_eq!(leading_number("4294967295.idx"), Some(u32::MAX));
        for other in ["42.run", "0000000042", "000000004x.run", "9999999999.run", "LOCK"] {
            assert_eq!(leading_number(other), None, "{other}");
        }
    }

    #[test]
    fn a_new_store_directory_is_created_with_its_ancestors() {
        let root = std::env::temp_dir().join(format!("hr-store-dir-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let deep = root.join("a").join("b").join("store");
        let dir = StoreDir::open_writer(&deep).unwrap();
        assert!(deep.join(LOCK_NAME).is_file());
        // A second open of a directory that exists changes nothing, and a
        // file in the way is an error, not something to replace.
        drop(dir);
        drop(StoreDir::open_writer(&deep).unwrap());
        fs::write(root.join("file"), b"x").unwrap();
        assert!(matches!(
            StoreDir::open_writer(&root.join("file").join("store")),
            Err(StoreError::Io { op: "create directory", .. })
        ));
        // Setting a file aside twice under one name keeps both.
        let dir = StoreDir::open_writer(&deep).unwrap();
        for content in [&b"first"[..], b"second"] {
            let path = dir.final_path(7, "run");
            fs::write(&path, content).unwrap();
            dir.set_aside(&path).unwrap();
        }
        assert_eq!(fs::read(deep.join("0000000007.run.damaged")).unwrap(), b"first");
        assert_eq!(fs::read(deep.join("0000000007.run.damaged.1")).unwrap(), b"second");
        // Both keep the number taken.
        dir.list().unwrap();
        assert_eq!(dir.reserve_number().unwrap(), 8);
        drop(dir);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn numbers_are_reserved_once_and_stop_at_the_end() {
        let dir = StoreDir::open_reader(Path::new("/nonexistent"));
        assert_eq!(dir.reserve_number().unwrap(), 1);
        dir.seen_number(7);
        dir.seen_number(3);
        assert_eq!(dir.reserve_number().unwrap(), 8);
        dir.seen_number(u32::MAX - 1);
        assert!(matches!(dir.reserve_number(), Err(StoreError::NumbersExhausted { .. })));
        assert!(matches!(dir.reserve_number(), Err(StoreError::NumbersExhausted { .. })));
        assert_eq!(
            dir.final_path(42, "run").file_name().unwrap().to_str().unwrap(),
            "0000000042.run"
        );
    }
}
