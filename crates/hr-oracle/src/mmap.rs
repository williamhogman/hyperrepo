//! Write to a file through a shared writable mapping.
//!
//! This is the only unsafe code in the oracle. std offers no mmap, and the
//! mapped write is one of the traps the oracle exists to probe: a mount that
//! does not see page-cache writes will serve stale content or a stale mtime.
#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

/// Copy `data` into `file` at `offset` through `MAP_SHARED`, then `msync` and
/// unmap, so that the change and its timestamp update are visible to the next
/// system call. The write is clamped to the current file size: a mapping
/// cannot grow a file.
pub(crate) fn mmap_write(file: &File, offset: u64, data: &[u8]) -> io::Result<()> {
    let len = usize::try_from(file.metadata()?.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "file too large to map"))?;
    if len == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "cannot map an empty file"));
    }
    let start = usize::try_from(offset).unwrap_or(usize::MAX).min(len - 1);
    let count = data.len().min(len - start);

    // SAFETY: the arguments describe a fresh shared mapping of `len` bytes of
    // an open, writable file descriptor; the kernel picks the address.
    let addr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if addr == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `addr..addr+len` is the mapping created above, `start + count`
    // is within it, and `data` is a separate allocation of at least `count`
    // bytes, so the ranges are valid and do not overlap.
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), addr.cast::<u8>().add(start), count);
    }

    // SAFETY: `addr` and `len` are exactly the mapping created above.
    let sync = unsafe { libc::msync(addr, len, libc::MS_SYNC) };
    let sync_err = (sync != 0).then(io::Error::last_os_error);

    // SAFETY: as above; the mapping is not used after this call.
    let unmap = unsafe { libc::munmap(addr, len) };
    if let Some(err) = sync_err {
        return Err(err);
    }
    if unmap != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
