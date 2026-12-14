//! A read-only memory map of a whole file.
//!
//! Runs and segments are immutable once they have their final name, so a
//! reader maps each file once and every lookup after that is plain memory
//! access: no system call, no copy, and the page cache is shared by every
//! process that maps the same file.

// The workspace denies unsafe code; mmap(2) cannot be called without it.
// Every block below states the invariant it relies on.
#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;

/// A read-only shared mapping of the first `len` bytes of a file.
#[derive(Debug)]
pub(crate) struct Mmap {
    /// Start of the mapping, or dangling when `len` is 0 (nothing mapped).
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping is read-only memory that this value owns until drop.
// Nothing in it is tied to a thread, and shared reads need no synchronisation.
unsafe impl Send for Mmap {}
// SAFETY: as above; `&Mmap` only allows reads.
unsafe impl Sync for Mmap {}

impl Mmap {
    /// Maps the first `len` bytes of `file` read-only.
    ///
    /// The caller passes the length it found with `fstat`, so the mapping
    /// never extends past the end of the file as it was then.
    pub(crate) fn map(file: &File, len: usize) -> io::Result<Mmap> {
        if len == 0 {
            // mmap rejects a zero length; an empty file maps to an empty slice.
            return Ok(Mmap { ptr: NonNull::dangling(), len: 0 });
        }
        // SAFETY: a null hint, a non-zero length, a valid open descriptor and
        // offset 0 are valid arguments. The result is checked before use.
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        match NonNull::new(addr.cast::<u8>()) {
            Some(ptr) => Ok(Mmap { ptr, len }),
            // mmap without MAP_FIXED never returns address 0 on success.
            None => Err(io::Error::other("mmap returned a null address")),
        }
    }

    /// The mapped bytes.
    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: `ptr` is valid for reads of `len` bytes until `self` is
        // dropped (or dangling with `len` 0, which is a valid empty slice),
        // and the returned borrow cannot outlive `self`. The bytes do not
        // change: the store only maps files that are complete and have their
        // final name, and no store code writes to such a file again
        // (FORMAT.md, "Immutability"). A file changed or truncated from
        // outside the store breaks that rule; the readers bound-check and
        // checksum everything they read, so the damage they can see is
        // reported, but truncation can still raise SIGBUS.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        if self.len != 0 {
            // SAFETY: `ptr` and `len` are exactly what mmap returned and was
            // asked for, and no borrow of the slice outlives `self`. The
            // result is ignored: munmap of a valid mapping cannot fail, and
            // there is nothing to do about it in a destructor.
            unsafe {
                libc::munmap(self.ptr.as_ptr().cast(), self.len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn maps_a_file_and_an_empty_file() {
        let dir = std::env::temp_dir().join(format!("hr-store-mmap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f");
        let mut file = File::create(&path).unwrap();
        file.write_all(b"hello mmap").unwrap();
        drop(file);
        let file = File::open(&path).unwrap();
        let map = Mmap::map(&file, 10).unwrap();
        drop(file);
        // The mapping outlives the descriptor and the directory entry.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(map.as_slice(), b"hello mmap");

        let empty = File::create(&path).unwrap();
        assert_eq!(Mmap::map(&empty, 0).unwrap().as_slice(), b"");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
