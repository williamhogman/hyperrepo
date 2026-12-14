//! Linux only: the system calls of the holder and of snapfs.
//!
//! Everything here is a thin wrapper with no policy; the logic is in the
//! portable modules. This is the one module of the crate that may use
//! `unsafe`, for the system calls and for viewing the mapped node table
//! memory as atomic words; each block states the invariant it relies on.
//! Tests of this module need Linux, and the mount needs root or a user
//! namespace.
//!
//! Three groups:
//!
//! - the session: [`mount`], [`open_session`], [`clone_session`],
//!   [`DevFuse`], [`unmount`];
//! - the node table memory: [`node_memfd`], [`map_node_memfd`];
//! - the holder socket: [`listen`], [`accept`], [`connect`],
//!   [`send_packet`], [`recv_packet`], [`attach`], and what a one-thread
//!   `poll` loop needs, [`poll_readable`] and [`termination_signals`].

#![allow(unsafe_code)]

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use crate::FuseError;
use crate::abi;
use crate::holder::{Handover, HandoverBatch, HandoverReader, MAX_PACKET_LEN, MAX_THREADS};
use crate::mem::NodeMem;
use crate::session::{C5, InitRequest, Negotiated, negotiate};
use crate::transport::{Transport, TransportError};

/// Most descriptors one packet carries: the kernel's `SCM_MAX_FD`.
const MAX_PACKET_FDS: usize = MAX_THREADS as usize + 1;

fn os(op: &'static str) -> FuseError {
    FuseError::Os { op, source: io::Error::last_os_error() }
}

fn invalid(op: &'static str, detail: &str) -> FuseError {
    FuseError::Os { op, source: io::Error::new(io::ErrorKind::InvalidInput, detail.to_owned()) }
}

fn c_path(op: &'static str, path: &Path) -> Result<CString, FuseError> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| invalid(op, "the path holds a NUL byte"))
}

fn open_dev_fuse() -> Result<OwnedFd, FuseError> {
    // std opens with O_CLOEXEC.
    File::options()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .map(OwnedFd::from)
        .map_err(|source| FuseError::Os { op: "open /dev/fuse", source })
}

/// A `/dev/fuse` descriptor as a [`Transport`]: `read(2)` and
/// `writev(2)`. `ENOENT` from a write is
/// [`TransportError::NotInFlight`]; `ENODEV` from either is
/// [`TransportError::SessionGone`].
#[derive(Debug)]
pub struct DevFuse {
    fd: OwnedFd,
}

impl DevFuse {
    /// Wrap a descriptor: the holder's own, or a duplicate received in a
    /// handover. Both name the same kernel object, so a request read
    /// through one may be answered through the other.
    #[must_use]
    pub fn new(fd: OwnedFd) -> DevFuse {
        DevFuse { fd }
    }

    /// The descriptor.
    #[must_use]
    pub fn fd(&self) -> &OwnedFd {
        &self.fd
    }

    /// Read one request if one is queued, for a descriptor made
    /// non-blocking with [`set_nonblocking`]: `None` when the queue is
    /// empty. On a blocking descriptor this is [`Transport::recv`].
    pub fn try_recv(&self, buffer: &mut [u8]) -> Result<Option<usize>, TransportError> {
        loop {
            // SAFETY: `buffer` is valid for writes of `buffer.len()` bytes
            // for the whole call, and the descriptor is open: `self` owns
            // it.
            let read = unsafe {
                libc::read(self.fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len())
            };
            if let Ok(len) = usize::try_from(read) {
                return Ok(Some(len));
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                // EINTR: a signal. ENOENT: the request was interrupted
                // before it was copied out; the kernel dropped it.
                Some(libc::EINTR | libc::ENOENT) => {}
                Some(libc::EAGAIN) => return Ok(None),
                Some(libc::ENODEV) => return Err(TransportError::SessionGone),
                _ => return Err(TransportError::Io(error)),
            }
        }
    }
}

impl Transport for DevFuse {
    fn recv(&self, buffer: &mut [u8]) -> Result<usize, TransportError> {
        self.try_recv(buffer)?.ok_or_else(|| {
            TransportError::Io(io::Error::new(
                io::ErrorKind::WouldBlock,
                "recv on a non-blocking FUSE descriptor",
            ))
        })
    }

    fn send(&self, parts: &[&[u8]]) -> Result<(), TransportError> {
        let total: usize = parts.iter().map(|part| part.len()).sum();
        // The kernel takes a reply in one write or not at all, so every
        // part goes into one writev, with no retry: a second write of an
        // accepted reply would find nothing in flight.
        let vectors: Vec<libc::iovec> = parts
            .iter()
            .map(|part| libc::iovec {
                iov_base: part.as_ptr().cast_mut().cast(),
                iov_len: part.len(),
            })
            .collect();
        let count = libc::c_int::try_from(vectors.len()).map_err(|_| {
            TransportError::Io(io::Error::new(io::ErrorKind::InvalidInput, "too many reply parts"))
        })?;
        // SAFETY: every iovec points at a live slice of `parts` with its
        // own length, `vectors` outlives the call, and writev only reads
        // through the pointers.
        let written = unsafe { libc::writev(self.fd.as_raw_fd(), vectors.as_ptr(), count) };
        match usize::try_from(written) {
            Ok(len) if len == total => Ok(()),
            Ok(len) => Err(TransportError::Io(io::Error::other(format!(
                "the kernel took {len} of {total} reply bytes"
            )))),
            Err(_) => {
                let error = io::Error::last_os_error();
                Err(match error.raw_os_error() {
                    Some(libc::ENOENT) => TransportError::NotInFlight,
                    Some(libc::ENODEV) => TransportError::SessionGone,
                    _ => TransportError::Io(error),
                })
            }
        }
    }
}

/// Make reads of this descriptor return at once when nothing is queued.
/// The flag belongs to the open file: every duplicate shares it, a clone
/// ([`clone_session`]) does not. The holder sets it on the one descriptor
/// it reads itself and never hands that one to a snapfs.
pub fn set_nonblocking(fd: &OwnedFd) -> Result<(), FuseError> {
    // SAFETY: fcntl with F_GETFL and F_SETFL takes no pointer; the
    // descriptor is open for the whole call.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(os("fcntl(F_GETFL)"));
    }
    // SAFETY: as above.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(os("fcntl(F_SETFL)"));
    }
    Ok(())
}

/// Open `/dev/fuse` and mount snapfs read-only at `mountpoint` with the
/// c5 options, `nosuid,nodev`, by `mount(2)`. Never through
/// `fusermount3`: it is setuid, confined by AppArmor on the rig, and
/// blocked by `no_new_privs` in a pod. Needs `CAP_SYS_ADMIN` in the
/// mount's user namespace. Returns the session's first descriptor, before
/// INIT. The mount shows as type `fuse.snapfs`, source `snapfs`.
pub fn mount(mountpoint: &Path, c5: &C5) -> Result<OwnedFd, FuseError> {
    let fd = open_dev_fuse()?;
    let target = c_path("mount", mountpoint)?;
    let options = CString::new(format!("fd={},{}", fd.as_raw_fd(), c5.mount_options))
        .map_err(|_| invalid("mount", "the options hold a NUL byte"))?;
    // SAFETY: the four pointers are NUL-terminated strings that live
    // until the call returns; the kernel copies what it keeps.
    let result = unsafe {
        libc::mount(
            c"snapfs".as_ptr(),
            target.as_ptr(),
            c"fuse.snapfs".as_ptr(),
            libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
            options.as_ptr().cast(),
        )
    };
    if result != 0 {
        return Err(os("mount snapfs"));
    }
    Ok(fd)
}

/// Unmount `mountpoint`. With `lazy` the mount is detached at once and
/// ends when its last user is gone (`MNT_DETACH`); without it a mount in
/// use fails with `EBUSY`. Returns `false` when `mountpoint` is not a
/// mount point (`EINVAL`): there was nothing to unmount.
pub fn unmount(mountpoint: &Path, lazy: bool) -> Result<bool, FuseError> {
    let target = c_path("unmount", mountpoint)?;
    let flags = if lazy { libc::MNT_DETACH } else { 0 };
    // SAFETY: `target` is a NUL-terminated string that lives until the
    // call returns.
    if unsafe { libc::umount2(target.as_ptr(), flags) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EINVAL) {
        return Ok(false);
    }
    Err(FuseError::Os { op: "unmount", source: error })
}

/// Clone a session descriptor (`FUSE_DEV_IOC_CLONE`): one per request
/// thread, so that threads do not share one queue lock. Each clone has
/// its own list of requests in flight. A clone whose last copy closes
/// fails what is in flight on it with `ECONNABORTED`, which is why the
/// holder keeps every one.
pub fn clone_session(session: &OwnedFd) -> Result<OwnedFd, FuseError> {
    let clone = open_dev_fuse()?;
    let mut source = libc::c_uint::try_from(session.as_raw_fd())
        .map_err(|_| invalid("clone the FUSE descriptor", "a closed descriptor"))?;
    // SAFETY: FUSE_DEV_IOC_CLONE reads one u32 through the pointer, which
    // points at a live local; both descriptors are open.
    let result = unsafe {
        libc::ioctl(clone.as_raw_fd(), libc::Ioctl::from(abi::DEV_IOC_CLONE), &raw mut source)
    };
    if result != 0 {
        return Err(os("clone the FUSE descriptor"));
    }
    Ok(clone)
}

/// A session past INIT.
#[derive(Debug)]
pub struct Session {
    /// What INIT agreed.
    pub negotiated: Negotiated,
    /// What the kernel offered: for the start line and `hr doctor`.
    pub offered: InitRequest,
    /// One descriptor per request thread, the mount's own first. A snapfs
    /// gets duplicates of these.
    pub descriptors: Vec<DevFuse>,
    /// One more clone, non-blocking, that no snapfs gets: the holder
    /// reads and answers on it while detached.
    pub own: DevFuse,
}

/// Mount at `mountpoint`, complete INIT and clone the descriptors:
/// step 1 of the holder's start. A kernel that `session::negotiate`
/// refuses gets no reply; the mount is removed and the refusal returned.
pub fn open_session(mountpoint: &Path, c5: &C5) -> Result<Session, FuseError> {
    let first = DevFuse::new(mount(mountpoint, c5)?);
    let established = (|| {
        let mut request = vec![0u8; abi::MIN_READ_BUFFER];
        let len = first.recv(&mut request)?;
        let offered = InitRequest::parse(&request[..len])?;
        let (negotiated, reply) = negotiate(&request[..len], c5)?;
        first.send(&[&reply])?;
        let own = DevFuse::new(clone_session(first.fd())?);
        set_nonblocking(own.fd())?;
        let mut clones = Vec::new();
        for _ in 1..c5.threads {
            clones.push(DevFuse::new(clone_session(first.fd())?));
        }
        Ok((negotiated, offered, own, clones))
    })();
    match established {
        Ok((negotiated, offered, own, clones)) => {
            let mut descriptors = vec![first];
            descriptors.extend(clones);
            Ok(Session { negotiated, offered, descriptors, own })
        }
        Err(error) => match unmount(mountpoint, true) {
            Ok(_) => Err(error),
            Err(left) => Err(match error {
                FuseError::Unsupported(text) => FuseError::Unsupported(format!(
                    "{text}; the mount could not be removed: {left}"
                )),
                other => FuseError::Os {
                    op: "open the session",
                    source: io::Error::other(format!(
                        "{other}; the mount could not be removed: {left}"
                    )),
                },
            }),
        },
    }
}

/// Node table memory in a memfd. The holder creates it empty and keeps
/// the descriptor; `reserve` is the address space every snapfs will map,
/// checked here so that a wrong number fails the holder's start and not a
/// later attach. The memfd is sealed against shrinking: a mapping can
/// then never lose a page it may touch.
pub fn node_memfd(reserve: u64) -> Result<OwnedFd, FuseError> {
    reserved_words(reserve)?;
    // SAFETY: the name is a NUL-terminated literal.
    let raw = unsafe {
        libc::memfd_create(c"hr-node-table".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
    };
    if raw < 0 {
        return Err(os("memfd_create"));
    }
    // SAFETY: `raw` is a descriptor memfd_create just returned and
    // nothing else owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: fcntl with F_ADD_SEALS takes an integer; the descriptor is
    // open.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } != 0 {
        return Err(os("seal the node table memfd"));
    }
    Ok(fd)
}

fn reserved_words(reserve: u64) -> Result<usize, FuseError> {
    usize::try_from(reserve)
        .ok()
        .filter(|bytes| *bytes >= 8 && bytes % 8 == 0)
        .map(|bytes| bytes / 8)
        .ok_or_else(|| {
            FuseError::Mem(format!(
                "a reservation of {reserve} bytes is not a positive multiple of 8 that fits the \
                 address space"
            ))
        })
}

fn file_len(fd: &OwnedFd) -> Result<usize, FuseError> {
    // SAFETY: a zeroed `stat` is a valid value of the plain C struct.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat writes one `stat` through the pointer, which points
    // at a live local; the descriptor is open.
    if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut stat) } != 0 {
        return Err(os("fstat the node table memfd"));
    }
    usize::try_from(stat.st_size).map_err(|_| FuseError::Mem("a negative memfd size".to_owned()))
}

/// The node table memfd, mapped.
#[derive(Debug)]
struct MappedMem {
    fd: OwnedFd,
    base: NonNull<AtomicU64>,
    reserved_words: usize,
    usable: AtomicUsize,
    grow: Mutex<()>,
}

// SAFETY: the mapping is shared memory that every thread and process
// reaches only through atomic words; `base` is never changed after
// construction and the descriptor is only used for fstat and ftruncate.
unsafe impl Send for MappedMem {}
// SAFETY: as for Send: all access to the words is atomic, and growth is
// serialized by the `grow` mutex.
unsafe impl Sync for MappedMem {}

impl NodeMem for MappedMem {
    fn words(&self) -> &[AtomicU64] {
        let usable = self.usable.load(Ordering::Acquire);
        // SAFETY: `base` is the start of a shared mapping of
        // `reserved_words * 8` bytes that lives as long as `self` and is
        // page aligned, so aligned for u64. `usable` never exceeds
        // `reserved_words` and never exceeds the memfd's size in words,
        // and the memfd is sealed against shrinking, so every word of
        // the slice is backed. Every process that maps the memfd accesses
        // it only through atomics, so shared references to the words are
        // sound while they change.
        unsafe { std::slice::from_raw_parts(self.base.as_ptr(), usable) }
    }

    fn grow(&self, words: usize) -> Result<(), FuseError> {
        if words > self.reserved_words {
            return Err(FuseError::Mem(format!(
                "{words} words wanted, {} reserved",
                self.reserved_words
            )));
        }
        if words <= self.usable.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self.grow.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let wanted = words * 8;
        let mut len = file_len(&self.fd)?;
        if len < wanted {
            let size = libc::off_t::try_from(wanted)
                .map_err(|_| FuseError::Mem(format!("{wanted} bytes do not fit a file size")))?;
            // SAFETY: ftruncate takes no pointer; the descriptor is open.
            // It only ever extends: `wanted` is above the current size.
            if unsafe { libc::ftruncate(self.fd.as_raw_fd(), size) } != 0 {
                return Err(os("grow the node table memfd"));
            }
            len = wanted;
        }
        self.usable.fetch_max((len / 8).min(self.reserved_words), Ordering::AcqRel);
        Ok(())
    }

    fn reserved_words(&self) -> usize {
        self.reserved_words
    }
}

impl Drop for MappedMem {
    fn drop(&mut self) {
        // SAFETY: `base` and the length are those of the mapping made in
        // `map_node_memfd`, unmapped exactly once; no slice of it can
        // outlive `self`, because `words` borrows `self`.
        unsafe {
            libc::munmap(self.base.as_ptr().cast(), self.reserved_words * 8);
        }
    }
}

/// Map node table memory from the descriptor of a handover: `reserve`
/// bytes of address space, shared, of which the memfd's current size
/// (read with `fstat` here, never taken from the holder) is usable.
/// [`NodeMem::grow`] extends the memfd with `ftruncate`; the mapping does
/// not move. A descriptor that is not sealed against shrinking is
/// refused: a shrink would turn a load into `SIGBUS`.
pub fn map_node_memfd(fd: &OwnedFd, reserve: u64) -> Result<Box<dyn NodeMem>, FuseError> {
    let reserved_words = reserved_words(reserve)?;
    // SAFETY: fcntl with F_GET_SEALS takes no pointer; the descriptor is
    // open.
    let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
    if seals < 0 || seals & libc::F_SEAL_SHRINK == 0 {
        return Err(FuseError::Mem(
            "the node table descriptor is not a memfd sealed against shrinking".to_owned(),
        ));
    }
    let fd = fd
        .try_clone()
        .map_err(|source| FuseError::Os { op: "dup the node table memfd", source })?;
    let usable = (file_len(&fd)? / 8).min(reserved_words);
    // SAFETY: a new shared mapping at an address the kernel chooses, of a
    // descriptor that is open; no existing memory is touched. Pages past
    // the memfd's size are mapped and never accessed: `words` stops at
    // the size.
    let base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            reserved_words * 8,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if base == libc::MAP_FAILED {
        return Err(os("map the node table memfd"));
    }
    let base = NonNull::new(base.cast::<AtomicU64>())
        .ok_or_else(|| FuseError::Mem("the node table was mapped at address 0".to_owned()))?;
    Ok(Box::new(MappedMem {
        fd,
        base,
        reserved_words,
        usable: AtomicUsize::new(usable),
        grow: Mutex::new(()),
    }))
}

fn unix_address(op: &'static str, path: &Path) -> Result<libc::sockaddr_un, FuseError> {
    // SAFETY: a zeroed sockaddr_un is a valid value of the plain C struct.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).unwrap_or_default();
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(invalid(op, "the socket path is too long for a Unix socket address"));
    }
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = libc::c_char::from_ne_bytes([*byte]);
    }
    Ok(address)
}

fn seqpacket_socket(op: &'static str) -> Result<OwnedFd, FuseError> {
    // SAFETY: socket takes no pointer.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(os(op));
    }
    // SAFETY: `raw` is a descriptor socket just returned and nothing else
    // owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// A length for a C call that takes it in 32 bits. Every length passed
/// here is the size of a small struct or of a control buffer.
fn len32(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

fn address_len() -> libc::socklen_t {
    len32(size_of::<libc::sockaddr_un>())
}

/// Listen on a `SOCK_SEQPACKET` Unix socket at `path`: the holder's
/// socket. The path must not exist.
pub fn listen(path: &Path) -> Result<OwnedFd, FuseError> {
    let address = unix_address("bind the holder socket", path)?;
    let socket = seqpacket_socket("create the holder socket")?;
    // SAFETY: `address` is a live sockaddr_un and `address_len` its size.
    if unsafe { libc::bind(socket.as_raw_fd(), (&raw const address).cast(), address_len()) } != 0 {
        return Err(os("bind the holder socket"));
    }
    // SAFETY: listen takes no pointer. One snapfs attaches at a time; the
    // backlog only has to hold a connection the holder refuses next.
    if unsafe { libc::listen(socket.as_raw_fd(), 4) } != 0 {
        return Err(os("listen on the holder socket"));
    }
    Ok(socket)
}

/// Accept one connection. A send to it that the peer does not take
/// within `send_timeout` fails, so that a snapfs that stops reading
/// cannot block the holder for longer.
pub fn accept(listener: &OwnedFd, send_timeout: Duration) -> Result<OwnedFd, FuseError> {
    // SAFETY: accept4 with null address pointers stores no address.
    let raw = unsafe {
        libc::accept4(
            listener.as_raw_fd(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            libc::SOCK_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(os("accept on the holder socket"));
    }
    // SAFETY: `raw` is a descriptor accept4 just returned and nothing
    // else owns it.
    let connection = unsafe { OwnedFd::from_raw_fd(raw) };
    let timeout = libc::timeval {
        tv_sec: libc::time_t::try_from(send_timeout.as_secs()).unwrap_or(libc::time_t::MAX),
        tv_usec: libc::suseconds_t::from(send_timeout.subsec_micros().max(1).cast_signed()),
    };
    // SAFETY: setsockopt reads one timeval through the pointer, which
    // points at a live local of the size passed.
    let result = unsafe {
        libc::setsockopt(
            connection.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&raw const timeout).cast(),
            len32(size_of::<libc::timeval>()),
        )
    };
    if result != 0 {
        return Err(os("bound sends on the holder connection"));
    }
    Ok(connection)
}

/// Connect to the holder's socket: the snapfs side.
pub fn connect(path: &Path) -> Result<OwnedFd, FuseError> {
    let address = unix_address("connect to the holder", path)?;
    let socket = seqpacket_socket("create a socket to the holder")?;
    // SAFETY: `address` is a live sockaddr_un and `address_len` its size.
    if unsafe { libc::connect(socket.as_raw_fd(), (&raw const address).cast(), address_len()) } != 0
    {
        return Err(os("connect to the holder"));
    }
    Ok(socket)
}

/// A control message buffer for `fds` descriptors, aligned as a
/// `cmsghdr` must be, and its length in bytes.
fn control_buffer(fds: usize) -> (Vec<u64>, usize) {
    // SAFETY: CMSG_SPACE is arithmetic on its argument.
    let space = unsafe { libc::CMSG_SPACE(len32(fds * size_of::<RawFd>())) } as usize;
    (vec![0u64; space.div_ceil(8)], space)
}

/// Send one packet with descriptors over a `SOCK_SEQPACKET` socket
/// (`SCM_RIGHTS`). The receiver gets duplicates; the sender keeps its
/// own.
pub fn send_packet(socket: &OwnedFd, body: &[u8], fds: &[&OwnedFd]) -> Result<(), FuseError> {
    if fds.len() > MAX_PACKET_FDS {
        return Err(invalid("send a holder packet", "more descriptors than one message carries"));
    }
    let raw: Vec<RawFd> = fds.iter().map(|fd| fd.as_raw_fd()).collect();
    let (mut control, space) = control_buffer(raw.len());
    let mut vector = libc::iovec { iov_base: body.as_ptr().cast_mut().cast(), iov_len: body.len() };
    // SAFETY: a zeroed msghdr is a valid value of the plain C struct.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut vector;
    message.msg_iovlen = 1;
    if !raw.is_empty() {
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = space as _;
        let payload = raw.len() * size_of::<RawFd>();
        // SAFETY: `control` holds CMSG_SPACE(payload) bytes aligned for a
        // cmsghdr, so the first header and `payload` bytes of data after
        // it are inside the buffer; `raw` holds `payload` bytes.
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&raw const message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(len32(payload)) as _;
            std::ptr::copy_nonoverlapping(
                raw.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(header),
                payload,
            );
        }
    }
    loop {
        // SAFETY: `message` points at `vector` and `control`, which live
        // until the call returns, and `vector` at `body`; sendmsg only
        // reads through them. MSG_NOSIGNAL: a closed peer is an error
        // here, not a signal.
        let sent =
            unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const message, libc::MSG_NOSIGNAL) };
        match usize::try_from(sent) {
            Ok(len) if len == body.len() => return Ok(()),
            Ok(_) => return Err(invalid("send a holder packet", "the packet was cut")),
            Err(_) if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(os("send a holder packet")),
        }
    }
}

/// Receive one packet and its descriptors. `body` is replaced by the
/// packet; it is empty when the peer closed the connection, which no
/// packet is: each starts with its kind.
pub fn recv_packet(socket: &OwnedFd, body: &mut Vec<u8>) -> Result<Vec<OwnedFd>, FuseError> {
    body.clear();
    body.resize(MAX_PACKET_LEN, 0);
    let (mut control, space) = control_buffer(MAX_PACKET_FDS);
    let mut vector = libc::iovec { iov_base: body.as_mut_ptr().cast(), iov_len: body.len() };
    // SAFETY: a zeroed msghdr is a valid value of the plain C struct.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut vector;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = space as _;
    let received = loop {
        // SAFETY: `message` points at `vector` and `control`, which live
        // until the call returns and are valid for writes of the lengths
        // given. MSG_CMSG_CLOEXEC: received descriptors do not leak into
        // a child.
        let received =
            unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut message, libc::MSG_CMSG_CLOEXEC) };
        match usize::try_from(received) {
            Ok(len) => break len,
            Err(_) if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                body.clear();
                return Err(os("receive a holder packet"));
            }
        }
    };
    body.truncate(received);

    let mut fds = Vec::new();
    // SAFETY: the kernel filled `control` up to `msg_controllen` with
    // well-formed control messages; CMSG_FIRSTHDR and CMSG_NXTHDR stay
    // inside that length, and the data of an SCM_RIGHTS message is
    // `cmsg_len - CMSG_LEN(0)` bytes of descriptors, each of which this
    // process now owns exactly once.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&raw const message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let payload = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let data = libc::CMSG_DATA(header);
                for index in 0..payload / size_of::<RawFd>() {
                    let raw = data.add(index * size_of::<RawFd>()).cast::<RawFd>().read_unaligned();
                    fds.push(OwnedFd::from_raw_fd(raw));
                }
            }
            header = libc::CMSG_NXTHDR(&raw const message, header);
        }
    }
    if message.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
        // The descriptors that did arrive are closed with `fds`.
        return Err(FuseError::Malformed {
            what: "holder packet",
            detail: "longer than the protocol allows".to_owned(),
        });
    }
    Ok(fds)
}

/// A session taken from the holder: everything a snapfs needs before it
/// serves.
#[derive(Debug)]
pub struct Attached {
    /// The connection to the holder. The holder acts when it closes.
    pub connection: OwnedFd,
    /// The body of `Hello`.
    pub handover: Handover,
    /// The node table memfd, for [`map_node_memfd`] with
    /// `handover.node_table_reserve`.
    pub node_table: OwnedFd,
    /// `handover.threads` FUSE descriptors, one per request thread.
    pub descriptors: Vec<DevFuse>,
    /// The kept FORGET messages and the ages of what the holder had
    /// parked.
    pub batch: HandoverBatch,
}

/// Connect to the holder at `socket` and receive the handover up to
/// `HandoverEnd`: step 3 of a snapfs start. What follows is the
/// caller's: apply the forgets, seed the ages, write
/// `abi::resend_notification` once on any descriptor, then send a
/// `Serving` packet. A holder that has a snapfs attached closes the
/// connection at once, which is the `ConnectionRefused` error here.
pub fn attach(socket: &Path) -> Result<Attached, FuseError> {
    let connection = connect(socket)?;
    let mut reader = HandoverReader::new();
    let mut packet = Vec::new();
    let mut descriptors: Vec<OwnedFd> = Vec::new();
    let (handover, batch) = loop {
        let fds = recv_packet(&connection, &mut packet)?;
        if packet.is_empty() {
            return Err(FuseError::Os {
                op: "take the handover",
                source: io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "the holder closed the connection: another snapfs is attached",
                ),
            });
        }
        descriptors.extend(fds);
        if let Some(done) = reader.on_packet(&packet)? {
            break done;
        }
    };
    if descriptors.len() != usize::from(handover.threads) + 1 {
        return Err(FuseError::Malformed {
            what: "holder hello",
            detail: format!(
                "{} descriptors for {} threads and the node table",
                descriptors.len(),
                handover.threads
            ),
        });
    }
    let node_table = descriptors.remove(0);
    Ok(Attached {
        connection,
        handover,
        node_table,
        descriptors: descriptors.into_iter().map(DevFuse::new).collect(),
        batch,
    })
}

/// Wait until one of `fds` is readable, has an error or was closed by
/// its peer, or until `timeout` passed (`None`: no bound). Returns, per
/// descriptor, whether it is ready; all false after a timeout or a
/// signal.
pub fn poll_readable(fds: &[&OwnedFd], timeout: Option<Duration>) -> Result<Vec<bool>, FuseError> {
    let mut entries: Vec<libc::pollfd> = fds
        .iter()
        .map(|fd| libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 })
        .collect();
    // Rounded up, so that a caller that waits for an instant does not
    // wake just before it.
    let millis = timeout.map_or(-1, |timeout| {
        libc::c_int::try_from(timeout.as_nanos().div_ceil(1_000_000)).unwrap_or(libc::c_int::MAX)
    });
    // SAFETY: `entries` is a live array of `entries.len()` pollfd that
    // poll may write `revents` into.
    let ready = unsafe { libc::poll(entries.as_mut_ptr(), entries.len() as libc::nfds_t, millis) };
    if ready < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
        return Err(os("poll"));
    }
    Ok(entries.iter().map(|entry| ready > 0 && entry.revents != 0).collect())
}

/// Block SIGTERM and SIGINT for this thread and return a descriptor that
/// becomes readable when one of them arrives: how a one-thread `poll`
/// loop learns that it should stop. Call it before any thread is
/// started.
pub fn termination_signals() -> Result<OwnedFd, FuseError> {
    // SAFETY: a zeroed sigset_t is a valid argument for sigemptyset,
    // which initializes it.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: the three calls write and read the live local `set`; the
    // signal numbers are valid.
    let raw = unsafe {
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, libc::SIGTERM);
        libc::sigaddset(&raw mut set, libc::SIGINT);
        let blocked = libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut());
        if blocked != 0 {
            return Err(FuseError::Os {
                op: "block the termination signals",
                source: io::Error::from_raw_os_error(blocked),
            });
        }
        libc::signalfd(-1, &raw const set, libc::SFD_CLOEXEC)
    };
    if raw < 0 {
        return Err(os("signalfd"));
    }
    // SAFETY: `raw` is a descriptor signalfd just returned and nothing
    // else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}
