//! The system calls the agent needs that the standard library does not
//! have: the credentials of a socket's peer, a clock by id, and a timer
//! descriptor that reports every set of the realtime clock.
//!
//! This module is the only place of the crate that may use `unsafe`.
//! Each call is a thin wrapper with no policy.

// `getsockopt(2)`, `getpeereid(3)`, `clock_gettime(2)` and
// `timerfd_create(2)`: std has none of them on a stable release.
#![allow(unsafe_code)]

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use crate::agent::Peer;

/// The credentials of the process at the other end of a connected Unix
/// stream socket, as the kernel recorded them at `connect(2)`.
#[cfg(target_os = "linux")]
pub(crate) fn peer_credentials(stream: &UnixStream) -> io::Result<Peer> {
    let mut credentials = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut length = libc::socklen_t::try_from(size_of::<libc::ucred>())
        .map_err(|_| io::Error::other("the size of ucred does not fit socklen_t"))?;
    // SAFETY: `stream` is an open socket for the whole call; the option
    // value points at a `ucred` this frame owns, and `length` holds its
    // exact size, so the kernel writes inside it.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &raw mut length,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Peer {
        uid: credentials.uid,
        gid: credentials.gid,
        pid: u32::try_from(credentials.pid).unwrap_or(0),
    })
}

/// The credentials of the process at the other end of a connected Unix
/// stream socket. The pid is not known on this platform and is 0.
#[cfg(not(target_os = "linux"))]
pub(crate) fn peer_credentials(stream: &UnixStream) -> io::Result<Peer> {
    let (mut uid, mut gid): (libc::uid_t, libc::gid_t) = (0, 0);
    // SAFETY: `stream` is an open socket for the whole call, and both
    // out pointers are valid for one write each.
    let status = unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut uid, &raw mut gid) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Peer { uid, gid, pid: 0 })
}

/// Which clock to read.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
pub(crate) enum ClockId {
    /// `CLOCK_REALTIME`.
    Realtime,
    /// `CLOCK_BOOTTIME`: counts suspend.
    Boottime,
}

/// One clock, in nanoseconds. Both ids are served through the vDSO.
#[cfg(target_os = "linux")]
pub(crate) fn clock_ns(clock: ClockId) -> io::Result<u64> {
    let id = match clock {
        ClockId::Realtime => libc::CLOCK_REALTIME,
        ClockId::Boottime => libc::CLOCK_BOOTTIME,
    };
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `time` is a valid timespec for the kernel to fill.
    let status = unsafe { libc::clock_gettime(id, &raw mut time) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    let seconds = u64::try_from(time.tv_sec).map_err(|_| io::Error::other("a negative clock"))?;
    let nanos = u64::try_from(time.tv_nsec).map_err(|_| io::Error::other("a negative clock"))?;
    Ok(seconds.saturating_mul(1_000_000_000).saturating_add(nanos))
}

/// A timer far in the future, in seconds since the Unix epoch: it never
/// fires, it only reports sets of the clock.
#[cfg(target_os = "linux")]
const NEVER_SECS: libc::time_t = 1 << 36;

/// A descriptor whose read fails with `ECANCELED` whenever the realtime
/// clock is set (`settimeofday(2)`, `clock_settime(2)`, a step by
/// `adjtimex(2)`): a timer on `CLOCK_REALTIME`, armed at an absolute
/// time that never comes, with `TFD_TIMER_CANCEL_ON_SET`.
#[cfg(target_os = "linux")]
pub(crate) fn clock_set_watch() -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    // SAFETY: the call takes two integers and returns a descriptor or -1.
    let raw = unsafe { libc::timerfd_create(libc::CLOCK_REALTIME, libc::TFD_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a descriptor the call above just made, owned by
    // nothing else.
    let watch = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
    let never = libc::itimerspec {
        it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
        it_value: libc::timespec { tv_sec: NEVER_SECS, tv_nsec: 0 },
    };
    // SAFETY: `never` is a valid itimerspec for the whole call, and the
    // old value is not asked for.
    let status = unsafe {
        libc::timerfd_settime(
            watch.as_raw_fd(),
            libc::TFD_TIMER_ABSTIME | libc::TFD_TIMER_CANCEL_ON_SET,
            &raw const never,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(watch)
}

/// Block until the realtime clock is set. `Ok(true)`: it was set.
/// `Ok(false)`: the timer fired, which the far date rules out.
#[cfg(target_os = "linux")]
pub(crate) fn wait_for_clock_set(watch: &std::os::fd::OwnedFd) -> io::Result<bool> {
    let mut ticks = [0u8; 8];
    loop {
        // SAFETY: `ticks` is valid for a write of its eight bytes, and
        // `watch` is open for the whole call.
        let read = unsafe { libc::read(watch.as_raw_fd(), ticks.as_mut_ptr().cast(), ticks.len()) };
        if read >= 0 {
            return Ok(false);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ECANCELED) => return Ok(true),
            Some(libc::EINTR) => {}
            _ => return Err(error),
        }
    }
}

/// Set the realtime clock: for the test of the watch, which needs root.
#[cfg(all(target_os = "linux", test))]
pub(crate) fn set_realtime_ns(ns: u64) -> io::Result<()> {
    let time = libc::timespec {
        tv_sec: libc::time_t::try_from(ns / 1_000_000_000)
            .map_err(|_| io::Error::other("a time beyond time_t"))?,
        tv_nsec: libc::c_long::try_from(ns % 1_000_000_000)
            .map_err(|_| io::Error::other("nanoseconds beyond c_long"))?,
    };
    // SAFETY: `time` is a valid timespec for the whole call.
    let status = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &raw const time) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
