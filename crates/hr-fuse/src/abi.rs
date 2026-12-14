//! The FUSE kernel wire format, as far as snapfs uses it.
//!
//! Source: Linux `include/uapi/linux/fuse.h`, protocol 7.40 and later
//! (Linux 6.9, the kernel floor of the privileged tier: it is the first
//! with `FUSE_NOTIFY_RESEND`). Every integer is native-endian in the
//! kernel; hyperrepo supports little-endian hosts only, and the fake
//! kernel uses the same encoding on any OS.
//!
//! Errno values are Linux's, on every host: a reply written on macOS in a
//! test carries the number the Linux kernel would see.
//!
//! Every size, offset, opcode, flag bit, notify code and errno here is
//! compiled out of the kernel's header and compared by
//! `tests/abi_header.rs`, on the VM [measured: Linux 7.0.0-15, protocol
//! 7.45, 2026-11-19].

/// Major version of the protocol.
pub const KERNEL_VERSION: u32 = 7;

/// Lowest minor version snapfs accepts in INIT, and the minor version
/// its reply states: the session speaks the formats of this version on
/// every kernel (`session::negotiate`).
pub const MIN_MINOR_VERSION: u32 = 40;

/// Node id of the mount root: `FUSE_ROOT_ID`. Equal to
/// `hr_core::ino::FUSE_ROOT_INO`, which a test in `hr-snapfs` pins; this
/// crate does not link hr-core.
pub const ROOT_ID: u64 = 1;

/// `FUSE_UNIQUE_RESEND`: set by the kernel in the `unique` of a request
/// it sends again after `FUSE_NOTIFY_RESEND`. A reply echoes `unique` as
/// it was read, with the bit.
pub const UNIQUE_RESEND: u64 = 1 << 63;

/// The identity of a request across resends: its `unique` without
/// [`UNIQUE_RESEND`]. The holder and snapfs key first-seen times by it.
#[must_use]
pub const fn request_key(unique: u64) -> u64 {
    unique & !UNIQUE_RESEND
}

/// Size of `fuse_statfs_out`.
pub const STATFS_OUT_LEN: usize = 80;

/// Size of `fuse_init_in` since protocol 7.36: what a kernel at or above
/// [`MIN_MINOR_VERSION`] sends after the header of INIT.
pub const INIT_IN_LEN: usize = 64;

/// Size of `fuse_init_out` since protocol 7.23.
pub const INIT_OUT_LEN: usize = 64;

/// `FUSE_DEV_IOC_CLONE`: `_IOR(229, 0, uint32_t)`. The argument is the
/// descriptor of the session to join.
pub const DEV_IOC_CLONE: u32 = 0x8004_e500;

/// Largest write the kernel may send: the value of `max_write` in the
/// INIT reply, and the kernel's minimum. The mount is read-only, so no
/// WRITE arrives; the kernel sizes its smallest accepted read buffer from
/// this number, which keeps [`MIN_READ_BUFFER`] enough for every request.
pub const MAX_WRITE: u32 = 4096;

/// `max_pages` in the INIT reply: [`MAX_REPLY_PAYLOAD`] in pages of
/// 4 KiB, which is also the kernel's default limit
/// (`fs.fuse.max_pages_limit`).
pub const INIT_MAX_PAGES: u16 = 256;

/// Size of `fuse_in_header`.
pub const IN_HEADER_LEN: usize = 40;

/// Size of `fuse_out_header`.
pub const OUT_HEADER_LEN: usize = 16;

/// Size of `fuse_attr`.
pub const ATTR_LEN: usize = 88;

/// Size of `fuse_entry_out`: the reply to LOOKUP.
pub const ENTRY_OUT_LEN: usize = 40 + ATTR_LEN;

/// Size of `fuse_attr_out`: the reply to GETATTR.
pub const ATTR_OUT_LEN: usize = 16 + ATTR_LEN;

/// Size of the fixed part of `fuse_direntplus`, before the name.
pub const DIRENTPLUS_LEN: usize = ENTRY_OUT_LEN + 24;

/// Smallest buffer a request thread may read into: the kernel refuses a
/// read shorter than `FUSE_MIN_READ_BUFFER`.
pub const MIN_READ_BUFFER: usize = 8192;

/// Largest READ and READDIRPLUS reply snapfs produces: 1 MiB, the
/// kernel's `max_pages` limit of 256 pages at 4 KiB.
pub const MAX_REPLY_PAYLOAD: usize = 1 << 20;

/// The value of an entry, attribute or negative timeout that never
/// expires. The kernel clamps it; the dentry is then valid until the
/// daemon invalidates it, which snapfs does only before dropping a commit
/// (architecture, sections 5.3 and 8.4).
pub const TIMEOUT_FOREVER_SECS: u64 = u64::MAX;

/// `FUSE_FLUSH`, which [`Opcode`] does not name: the core answers it like
/// any opcode it can do without. The kernel sends one on every close of
/// a file, at `exec` and at exit too, until one is answered `ENOSYS`;
/// after that it sends none for the life of the session. The holder
/// answers it too: parked, it would hold every close for the park
/// timeout while no snapfs is attached [run on Linux 7.0:
/// `tests/kernel_facts.rs`].
pub const FLUSH: u32 = 25;

/// INIT flags the c5 configuration asks for (architecture, section 5.3).
pub mod init_flags {
    /// `FUSE_ASYNC_READ`.
    pub const ASYNC_READ: u64 = 1 << 0;
    /// `FUSE_DO_READDIRPLUS`: READDIRPLUS with cached readdir.
    pub const DO_READDIRPLUS: u64 = 1 << 13;
    /// `FUSE_PARALLEL_DIROPS`: parallel directory operations.
    pub const PARALLEL_DIROPS: u64 = 1 << 18;
    /// `FUSE_NO_OPEN_SUPPORT`: OPEN answered `ENOSYS` once.
    pub const NO_OPEN_SUPPORT: u64 = 1 << 17;
    /// `FUSE_NO_OPENDIR_SUPPORT`: OPENDIR answered `ENOSYS` once.
    pub const NO_OPENDIR_SUPPORT: u64 = 1 << 24;
    /// `FUSE_MAX_PAGES`: replies up to `max_pages` pages.
    pub const MAX_PAGES: u64 = 1 << 22;
    /// `FUSE_CACHE_SYMLINKS`: READLINK once per inode.
    pub const CACHE_SYMLINKS: u64 = 1 << 23;
    /// `FUSE_INIT_EXT`: the flags field has a second word.
    pub const INIT_EXT: u64 = 1 << 30;
    /// `FUSE_NO_EXPORT_SUPPORT`: the kernel refuses file handles for this
    /// mount, so overlayfs stores no decodable origin.
    pub const NO_EXPORT_SUPPORT: u64 = 1 << 38;
    /// `FUSE_HAS_RESEND`: the kernel accepts `FUSE_NOTIFY_RESEND`.
    pub const HAS_RESEND: u64 = 1 << 39;
    /// What snapfs requires of the kernel. A kernel that lacks one is
    /// refused at the probe: the warm-path budgets cannot hold without
    /// them.
    pub const REQUIRED: u64 = DO_READDIRPLUS
        | PARALLEL_DIROPS
        | NO_OPEN_SUPPORT
        | NO_OPENDIR_SUPPORT
        | MAX_PAGES
        | CACHE_SYMLINKS
        | INIT_EXT
        | HAS_RESEND;
    /// Flags snapfs never sets: `FUSE_EXPORT_SUPPORT` (a copied-up file
    /// would return `ESTALE` after a remount), `FUSE_PASSTHROUGH` (it
    /// restores OPEN and RELEASE), `FUSE_WRITEBACK_CACHE`, `FUSE_POSIX_ACL`,
    /// and `FUSE_REQUEST_TIMEOUT` (protocol 7.43: the kernel's own request
    /// timeout aborts the connection, so it stays off).
    pub const FORBIDDEN: u64 = (1 << 4) | (1 << 16) | (1 << 20) | (1 << 37) | (1 << 42);

    /// The kernel's name of every flag this module names, for a refusal
    /// that says which flag is missing and for the check against the
    /// kernel's header.
    pub const NAMES: &[(u64, &str)] = &[
        (ASYNC_READ, "FUSE_ASYNC_READ"),
        (1 << 4, "FUSE_EXPORT_SUPPORT"),
        (DO_READDIRPLUS, "FUSE_DO_READDIRPLUS"),
        (1 << 16, "FUSE_WRITEBACK_CACHE"),
        (NO_OPEN_SUPPORT, "FUSE_NO_OPEN_SUPPORT"),
        (PARALLEL_DIROPS, "FUSE_PARALLEL_DIROPS"),
        (1 << 20, "FUSE_POSIX_ACL"),
        (MAX_PAGES, "FUSE_MAX_PAGES"),
        (CACHE_SYMLINKS, "FUSE_CACHE_SYMLINKS"),
        (NO_OPENDIR_SUPPORT, "FUSE_NO_OPENDIR_SUPPORT"),
        (INIT_EXT, "FUSE_INIT_EXT"),
        (1 << 37, "FUSE_PASSTHROUGH"),
        (NO_EXPORT_SUPPORT, "FUSE_NO_EXPORT_SUPPORT"),
        (HAS_RESEND, "FUSE_HAS_RESEND"),
        (1 << 42, "FUSE_REQUEST_TIMEOUT"),
    ];

    /// The names of the flags set in `flags`, in bit order; a bit this
    /// module does not name is printed as its number.
    #[must_use]
    pub fn names(flags: u64) -> Vec<String> {
        (0..64u32)
            .filter(|bit| flags & (1 << bit) != 0)
            .map(|bit| {
                NAMES
                    .iter()
                    .find(|(flag, _)| *flag == 1 << bit)
                    .map_or_else(|| format!("bit {bit}"), |(_, name)| (*name).to_owned())
            })
            .collect()
    }
}

/// Notification codes the daemon and the holder write.
pub mod notify {
    /// `FUSE_NOTIFY_INVAL_INODE`.
    pub const INVAL_INODE: i32 = 2;
    /// `FUSE_NOTIFY_INVAL_ENTRY`: before a commit's trees are dropped.
    pub const INVAL_ENTRY: i32 = 3;
    /// `FUSE_NOTIFY_RESEND` (Linux 6.9): ask the kernel to queue again
    /// every request that was read from any descriptor of the session and
    /// not answered. Written by the holder when a snapfs goes away and by
    /// a snapfs before it starts serving.
    pub const RESEND: i32 = 7;
}

/// A Linux errno, as the negative `error` of a reply header carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Errno(pub i32);

impl Errno {
    /// No such file or directory: an absent name, or a commit whose
    /// closure is not complete (never cached).
    pub const ENOENT: Errno = Errno(2);
    /// Interrupted.
    pub const EINTR: Errno = Errno(4);
    /// I/O error: missing data after the bound, corrupt data, a full
    /// store. Never cached by the kernel.
    pub const EIO: Errno = Errno(5);
    /// Not a directory.
    pub const ENOTDIR: Errno = Errno(20);
    /// Is a directory.
    pub const EISDIR: Errno = Errno(21);
    /// Invalid argument.
    pub const EINVAL: Errno = Errno(22);
    /// Inappropriate ioctl: the reply to every IOCTL (one per copy-up).
    pub const ENOTTY: Errno = Errno(25);
    /// Read-only file system: any write-side opcode.
    pub const EROFS: Errno = Errno(30);
    /// Function not implemented: OPEN and OPENDIR, once per session.
    pub const ENOSYS: Errno = Errno(38);
    /// No data: every xattr.
    pub const ENODATA: Errno = Errno(61);
    /// Stale handle: a node id the table does not hold.
    pub const ESTALE: Errno = Errno(116);
}

/// The opcodes snapfs distinguishes. Any other value is
/// [`Opcode::Other`] and gets `ENOSYS`, or `EROFS` for a write-side call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Opcode {
    /// 1.
    Lookup,
    /// 2. No reply.
    Forget,
    /// 3.
    Getattr,
    /// 5.
    Readlink,
    /// 14.
    Open,
    /// 15.
    Read,
    /// 17.
    Statfs,
    /// 18.
    Release,
    /// 22.
    Getxattr,
    /// 23.
    Listxattr,
    /// 26. Completed by the holder, never seen by the core.
    Init,
    /// 27.
    Opendir,
    /// 28.
    Readdir,
    /// 29.
    Releasedir,
    /// 34.
    Access,
    /// 36. No reply.
    Interrupt,
    /// 38.
    Destroy,
    /// 39.
    Ioctl,
    /// 42. No reply.
    BatchForget,
    /// 44.
    Readdirplus,
    /// Anything else, with its number.
    Other(u32),
}

impl Opcode {
    /// The opcode for a header value.
    #[must_use]
    pub const fn from_u32(raw: u32) -> Opcode {
        match raw {
            1 => Opcode::Lookup,
            2 => Opcode::Forget,
            3 => Opcode::Getattr,
            5 => Opcode::Readlink,
            14 => Opcode::Open,
            15 => Opcode::Read,
            17 => Opcode::Statfs,
            18 => Opcode::Release,
            22 => Opcode::Getxattr,
            23 => Opcode::Listxattr,
            26 => Opcode::Init,
            27 => Opcode::Opendir,
            28 => Opcode::Readdir,
            29 => Opcode::Releasedir,
            34 => Opcode::Access,
            36 => Opcode::Interrupt,
            38 => Opcode::Destroy,
            39 => Opcode::Ioctl,
            42 => Opcode::BatchForget,
            44 => Opcode::Readdirplus,
            other => Opcode::Other(other),
        }
    }

    /// The header value of this opcode.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        match self {
            Opcode::Lookup => 1,
            Opcode::Forget => 2,
            Opcode::Getattr => 3,
            Opcode::Readlink => 5,
            Opcode::Open => 14,
            Opcode::Read => 15,
            Opcode::Statfs => 17,
            Opcode::Release => 18,
            Opcode::Getxattr => 22,
            Opcode::Listxattr => 23,
            Opcode::Init => 26,
            Opcode::Opendir => 27,
            Opcode::Readdir => 28,
            Opcode::Releasedir => 29,
            Opcode::Access => 34,
            Opcode::Interrupt => 36,
            Opcode::Destroy => 38,
            Opcode::Ioctl => 39,
            Opcode::BatchForget => 42,
            Opcode::Readdirplus => 44,
            Opcode::Other(raw) => raw,
        }
    }

    /// Whether the kernel waits for a reply. A message without one is not
    /// a round trip in any budget.
    #[must_use]
    pub const fn expects_reply(self) -> bool {
        !matches!(self, Opcode::Forget | Opcode::BatchForget | Opcode::Interrupt)
    }
}

/// `fuse_in_header`: the first 40 bytes of every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InHeader {
    /// Length of the whole request.
    pub len: u32,
    /// The operation.
    pub opcode: Opcode,
    /// The request's id; a reply repeats it.
    pub unique: u64,
    /// The node the request is about.
    pub nodeid: u64,
    /// The caller's uid.
    pub uid: u32,
    /// The caller's gid.
    pub gid: u32,
    /// The caller's pid.
    pub pid: u32,
}

impl InHeader {
    /// Parse the header of a request. `None` when `request` is shorter
    /// than a header or than the length the header states.
    #[must_use]
    pub fn parse(request: &[u8]) -> Option<InHeader> {
        let header = request.get(..IN_HEADER_LEN)?;
        let u32_at = |at: usize| {
            u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
        };
        let u64_at = |at: usize| u64::from(u32_at(at)) | (u64::from(u32_at(at + 4)) << 32);
        let parsed = InHeader {
            len: u32_at(0),
            opcode: Opcode::from_u32(u32_at(4)),
            unique: u64_at(8),
            nodeid: u64_at(16),
            uid: u32_at(24),
            gid: u32_at(28),
            pid: u32_at(32),
        };
        (parsed.len as usize >= IN_HEADER_LEN && parsed.len as usize <= request.len())
            .then_some(parsed)
    }

    /// Encode the header: the fake kernel's side.
    #[must_use]
    pub fn encode(&self) -> [u8; IN_HEADER_LEN] {
        let mut out = [0u8; IN_HEADER_LEN];
        out[0..4].copy_from_slice(&self.len.to_le_bytes());
        out[4..8].copy_from_slice(&self.opcode.as_u32().to_le_bytes());
        out[8..16].copy_from_slice(&self.unique.to_le_bytes());
        out[16..24].copy_from_slice(&self.nodeid.to_le_bytes());
        out[24..28].copy_from_slice(&self.uid.to_le_bytes());
        out[28..32].copy_from_slice(&self.gid.to_le_bytes());
        out[32..36].copy_from_slice(&self.pid.to_le_bytes());
        out
    }
}

/// `fuse_out_header`: the first 16 bytes of every reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutHeader {
    /// Length of the whole reply.
    pub len: u32,
    /// 0, or a negated errno. For a notification: the notify code.
    pub error: i32,
    /// The request's id. 0 for a notification.
    pub unique: u64,
}

impl OutHeader {
    /// A reply header for a payload of `payload_len` bytes.
    #[must_use]
    pub fn ok(unique: u64, payload_len: usize) -> OutHeader {
        // A reply is at most MAX_REPLY_PAYLOAD plus a header.
        let len = u32::try_from(OUT_HEADER_LEN + payload_len).unwrap_or(u32::MAX);
        OutHeader { len, error: 0, unique }
    }

    /// An error reply header: no payload.
    #[must_use]
    pub const fn error(unique: u64, errno: Errno) -> OutHeader {
        OutHeader { len: 16, error: -errno.0, unique }
    }

    /// Encode the header.
    #[must_use]
    pub fn encode(&self) -> [u8; OUT_HEADER_LEN] {
        let mut out = [0u8; OUT_HEADER_LEN];
        out[0..4].copy_from_slice(&self.len.to_le_bytes());
        out[4..8].copy_from_slice(&self.error.to_le_bytes());
        out[8..16].copy_from_slice(&self.unique.to_le_bytes());
        out
    }

    /// Parse a reply header: the fake kernel's side.
    #[must_use]
    pub fn parse(reply: &[u8]) -> Option<OutHeader> {
        let header = reply.get(..OUT_HEADER_LEN)?;
        let mut unique = [0u8; 8];
        unique.copy_from_slice(&header[8..16]);
        Some(OutHeader {
            len: u32::from_le_bytes([header[0], header[1], header[2], header[3]]),
            error: i32::from_le_bytes([header[4], header[5], header[6], header[7]]),
            unique: u64::from_le_bytes(unique),
        })
    }
}

/// The reply to STATFS: constants, the same from snapfs and from the
/// holder while no snapfs is attached. Block size and fragment size 4,096,
/// longest name 255, every count zero: a read-only file system with no
/// space.
#[must_use]
pub fn statfs_reply(unique: u64) -> [u8; OUT_HEADER_LEN + STATFS_OUT_LEN] {
    let mut out = [0u8; OUT_HEADER_LEN + STATFS_OUT_LEN];
    out[..OUT_HEADER_LEN].copy_from_slice(&OutHeader::ok(unique, STATFS_OUT_LEN).encode());
    let body = OUT_HEADER_LEN;
    out[body + 40..body + 44].copy_from_slice(&4096u32.to_le_bytes());
    out[body + 44..body + 48].copy_from_slice(&255u32.to_le_bytes());
    out[body + 48..body + 52].copy_from_slice(&4096u32.to_le_bytes());
    out
}

/// The `FUSE_NOTIFY_RESEND` notification: a header and nothing else.
#[must_use]
pub fn resend_notification() -> [u8; OUT_HEADER_LEN] {
    OutHeader { len: 16, error: notify::RESEND, unique: 0 }.encode()
}

/// The request an INTERRUPT is about: the `unique` in `fuse_interrupt_in`.
#[must_use]
pub fn interrupt_target(request: &[u8]) -> Option<u64> {
    let body = request.get(IN_HEADER_LEN..IN_HEADER_LEN + 8)?;
    let mut unique = [0u8; 8];
    unique.copy_from_slice(body);
    Some(u64::from_le_bytes(unique))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_replies_have_the_kernel_sizes() {
        let reply = statfs_reply(7);
        let header = OutHeader::parse(&reply).unwrap();
        assert_eq!((header.len, header.error, header.unique), (96, 0, 7));
        let resend = OutHeader::parse(&resend_notification()).unwrap();
        assert_eq!((resend.unique, resend.error), (0, notify::RESEND));
        assert_eq!(request_key(UNIQUE_RESEND | 42), 42);
        let mut interrupt = InHeader {
            len: 48,
            opcode: Opcode::Interrupt,
            unique: 9,
            nodeid: 0,
            uid: 0,
            gid: 0,
            pid: 0,
        }
        .encode()
        .to_vec();
        interrupt.extend_from_slice(&(UNIQUE_RESEND | 42).to_le_bytes());
        assert_eq!(interrupt_target(&interrupt), Some(UNIQUE_RESEND | 42));
        assert_eq!(interrupt_target(&interrupt[..44]), None);
    }

    #[test]
    fn headers_round_trip() {
        let header = InHeader {
            len: 48,
            opcode: Opcode::Lookup,
            unique: 0x1122_3344_5566_7788,
            nodeid: 1 << 61,
            uid: 1000,
            gid: 1001,
            pid: 77,
        };
        let mut request = header.encode().to_vec();
        request.extend_from_slice(b"name\0\0\0\0");
        assert_eq!(InHeader::parse(&request), Some(header));
        assert_eq!(InHeader::parse(&request[..47]), None);
        assert_eq!(InHeader::parse(&request[..10]), None);

        let reply = OutHeader::error(9, Errno::ENOENT);
        assert_eq!(reply.error, -2);
        assert_eq!(OutHeader::parse(&reply.encode()), Some(reply));
        assert_eq!(OutHeader::ok(9, ENTRY_OUT_LEN).len, 144);
    }

    #[test]
    fn opcodes_round_trip_and_sizes_match_the_kernel() {
        for raw in 0..64u32 {
            assert_eq!(Opcode::from_u32(raw).as_u32(), raw);
        }
        assert!(!Opcode::Forget.expects_reply() && !Opcode::BatchForget.expects_reply());
        assert!(Opcode::Lookup.expects_reply() && Opcode::Other(99).expects_reply());
        // sizeof(struct fuse_entry_out), fuse_attr_out, fuse_direntplus.
        assert_eq!((ENTRY_OUT_LEN, ATTR_OUT_LEN, DIRENTPLUS_LEN), (128, 104, 152));
        assert_eq!(init_flags::REQUIRED & init_flags::FORBIDDEN, 0);
        assert_eq!(usize::from(INIT_MAX_PAGES) * 4096, MAX_REPLY_PAYLOAD);
    }

    #[test]
    fn every_required_and_forbidden_flag_has_its_kernel_name() {
        let named = init_flags::NAMES.iter().fold(0, |all, (flag, _)| all | flag);
        assert_eq!((init_flags::REQUIRED | init_flags::FORBIDDEN) & !named, 0);
        assert_eq!(
            init_flags::names(init_flags::HAS_RESEND | init_flags::ASYNC_READ | (1 << 63)),
            ["FUSE_ASYNC_READ", "FUSE_HAS_RESEND", "bit 63"]
        );
    }
}
