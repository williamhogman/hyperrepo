//! The names in a store directory, as the directory was at one moment.
//!
//! A reader finds the files of a store by listing its directory, and a
//! writer may be compacting meanwhile: it gives a new file its name and
//! then removes the files the new one replaces. The standard library
//! lists a directory through a buffer of 32 KiB, so a directory of more
//! than several hundred names takes several `getdents64` calls, and the
//! directory can change between two of them. A file that gets its name
//! behind the position of the listing and a file that is removed ahead of
//! it are then both absent from the result. Nothing fails, and the reader
//! holds neither the new file nor the files it replaced: ids the writer
//! acknowledged read as missing (the quorum review of 2026-11-22 ran
//! into this within minutes on ext4).
//!
//! One `getdents64` call cannot be torn that way. The kernel holds the
//! directory's lock for the length of the call (`iterate_dir` takes
//! `i_rwsem` of the directory shared), and whatever adds, renames or
//! removes a name in the directory takes the same lock exclusively. So
//! what one call returns is the directory at one moment. This module
//! reads the whole directory with one call into a buffer large enough
//! for it, and a second call that returns nothing confirms that the
//! first reached the end.
//!
//! That holds on Linux for file systems that fill the caller's buffer in
//! one call: ext4, XFS, Btrfs and tmpfs do. A file system that hands a
//! directory out in pieces whatever the buffer (a network or FUSE file
//! system) is listed in pieces as before, and on other systems the
//! standard library lists.

// The workspace denies unsafe code; getdents64(2) has no safe wrapper in
// the standard library or in this crate's dependencies. The one block
// below states the invariant it relies on.
#![cfg_attr(target_os = "linux", allow(unsafe_code))]

use std::ffi::OsString;
use std::io;
use std::path::Path;

/// The names in the directory at `path`, without `.` and `..`.
#[cfg(not(target_os = "linux"))]
pub(crate) fn list(path: &Path) -> io::Result<Vec<OsString>> {
    std::fs::read_dir(path)?.map(|entry| entry.map(|entry| entry.file_name())).collect()
}

/// The names in the directory at `path`, without `.` and `..`, from one
/// call if the file system allows it; see the module documentation.
#[cfg(target_os = "linux")]
pub(crate) fn list(path: &Path) -> io::Result<Vec<OsString>> {
    // A directory's size bounds its records only loosely (a record is
    // larger than an entry on disk), so the first buffer is generous,
    // and a call that fills its buffer is made again with a larger one.
    let size = usize::try_from(std::fs::metadata(path)?.len()).unwrap_or(usize::MAX);
    linux::list_with(path, size.saturating_mul(4)).map(|(names, _)| names)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// Offset of the record length and of the name in a `linux_dirent64`:
    /// inode number and offset (8 bytes each), then the record length
    /// (2 bytes), the type (1 byte) and the name, NUL-terminated.
    const AT_RECORD_LEN: usize = 16;
    const AT_NAME: usize = 19;
    /// The longest record: a name of 255 bytes and its NUL, padded to a
    /// multiple of 8. A call that leaves this much of its buffer unused
    /// did not stop for want of room.
    const MAX_RECORD: usize = (AT_NAME + 255 + 1).next_multiple_of(8);
    /// The smallest and the largest buffer for the one call. The largest
    /// holds over a million store file names.
    const MIN_BUFFER: usize = 64 << 10;
    const MAX_BUFFER: usize = 64 << 20;
    /// Buffer for the calls after the first.
    const REST_BUFFER: usize = 32 << 10;
    /// How often a listing that came in pieces is made again before it
    /// is taken as it is.
    const TRIES: usize = 3;

    /// One `getdents64` call: fills `buffer` with records and returns
    /// how many bytes it wrote, 0 at the end of the directory.
    fn getdents(dir: &File, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            // SAFETY: the kernel writes at most `buffer.len()` bytes to
            // the pointer, and `buffer` is valid for writes of that
            // length and borrowed exclusively for the call. The
            // descriptor is open: `dir` is borrowed for the call. The
            // length fits the kernel's 32-bit count: no buffer here is
            // larger than `MAX_BUFFER`.
            let written = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    dir.as_raw_fd(),
                    buffer.as_mut_ptr(),
                    buffer.len(),
                )
            };
            if let Ok(written) = usize::try_from(written) {
                return Ok(written);
            }
            let error = io::Error::last_os_error();
            // Interrupted before anything was written: the position has
            // not moved, so the call is made again.
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    /// Appends the names of the records in `records` to `names`.
    pub(super) fn parse(mut records: &[u8], names: &mut Vec<OsString>) -> io::Result<()> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "malformed directory record");
        while !records.is_empty() {
            let len = records
                .get(AT_RECORD_LEN..AT_RECORD_LEN + 2)
                .and_then(|bytes| bytes.first_chunk::<2>())
                .map(|bytes| usize::from(u16::from_ne_bytes(*bytes)))
                .ok_or_else(invalid)?;
            let name = records.get(AT_NAME..len).ok_or_else(invalid)?;
            let end = name.iter().position(|&byte| byte == 0).ok_or_else(invalid)?;
            let name = &name[..end];
            if name != b"." && name != b".." {
                names.push(OsStr::from_bytes(name).to_owned());
            }
            records = &records[len..];
        }
        Ok(())
    }

    /// The names in the directory at `path`, read with a first buffer
    /// of about `capacity` bytes, and whether one call returned the
    /// whole directory. If so, the names are the directory's content at
    /// one moment. If not, the listing was made in pieces, and a change
    /// made meanwhile may be half in it.
    pub(super) fn list_with(path: &Path, capacity: usize) -> io::Result<(Vec<OsString>, bool)> {
        let mut capacity = capacity.clamp(MIN_BUFFER, MAX_BUFFER);
        let mut tries = 0;
        loop {
            let dir = File::open(path)?;
            let mut buffer = vec![0u8; capacity];
            let written = getdents(&dir, &mut buffer)?;
            if capacity - written < MAX_RECORD && capacity < MAX_BUFFER {
                capacity = capacity.saturating_mul(4).min(MAX_BUFFER);
                continue;
            }
            let mut names = Vec::new();
            parse(&buffer[..written], &mut names)?;
            // The end of the directory is a call that returns nothing.
            // Anything it does return was not in the first call: the
            // listing is in pieces.
            let mut at_once = true;
            let mut rest = vec![0u8; REST_BUFFER];
            loop {
                let more = getdents(&dir, &mut rest)?;
                if more == 0 {
                    break;
                }
                at_once = false;
                parse(&rest[..more], &mut names)?;
            }
            tries += 1;
            if at_once || tries == TRIES {
                return Ok((names, at_once));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("hr-store-listing-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn sorted(names: &[OsString]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_str().unwrap().to_owned()).collect()
    }

    #[test]
    fn an_empty_and_a_small_directory_are_listed() {
        let root = scratch("small");
        let names = list(&root).unwrap();
        assert!(names.is_empty(), "{names:?}");
        for name in ["LOCK", "0000000001.seg", "tmp-1-2.idx"] {
            std::fs::write(root.join(name), b"").unwrap();
        }
        let names = list(&root).unwrap();
        let expected: BTreeSet<String> =
            ["LOCK", "0000000001.seg", "tmp-1-2.idx"].map(str::to_owned).into();
        assert_eq!(sorted(&names), expected);
        assert_eq!(names.len(), 3, "each name once");
        std::fs::remove_dir_all(&root).unwrap();
        let gone = list(&root).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);
    }

    /// The point of the module: a directory far larger than the standard
    /// library's listing buffer comes back from one call. 20,000 names
    /// of 14 bytes are 800,000 bytes of records. The second listing
    /// starts with the smallest buffer, which the records fill, so it
    /// also runs the growing of the buffer.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_large_directory_is_listed_by_one_call() {
        let root = scratch("large");
        let expected: BTreeSet<String> = (1..=20_000u32).map(|n| format!("{n:010}.seg")).collect();
        for name in &expected {
            std::fs::File::create(root.join(name)).unwrap();
        }
        let names = list(&root).unwrap();
        assert_eq!((names.len(), sorted(&names)), (expected.len(), expected.clone()));
        // The same with the smallest first buffer, and with a buffer
        // that is ample from the start.
        for capacity in [0, 8 << 20] {
            let (names, at_once) = linux::list_with(&root, capacity).unwrap();
            assert!(at_once, "the listing came in pieces (first buffer {capacity})");
            assert_eq!(names.len(), expected.len(), "each name once");
            assert_eq!(sorted(&names), expected);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_record_that_does_not_fit_its_buffer_is_refused() {
        // One record: inode, offset, length 24, type, then "a" and NULs.
        let mut record = vec![0u8; 24];
        record[16..18].copy_from_slice(&24u16.to_ne_bytes());
        record[19] = b'a';
        let mut names = Vec::new();
        linux::parse(&record, &mut names).unwrap();
        assert_eq!(names, [OsString::from("a")]);
        // The same record cut short, with a length past its end, and
        // with a name that never ends.
        let mut names = Vec::new();
        assert!(linux::parse(&record[..17], &mut names).is_err());
        let mut long = record.clone();
        long[16..18].copy_from_slice(&32u16.to_ne_bytes());
        assert!(linux::parse(&long, &mut names).is_err());
        let mut endless = record.clone();
        endless[19..].fill(b'a');
        assert!(linux::parse(&endless, &mut names).is_err());
        assert!(names.is_empty());
    }
}
