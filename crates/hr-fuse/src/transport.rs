//! The transport seam.
//!
//! The architecture owns the transport behind a trait, `/dev/fuse` first
//! and FUSE over io_uring as a later, measured upgrade (decision
//! `fuse-transport-is-owned-with-io-uring-as-a-later-upgrade`). The core
//! never sees a descriptor: it sees request bytes and writes reply bytes.
//!
//! One kernel rule shapes every user of this trait: **a reply is accepted
//! only on the descriptor its request was read from.** Each cloned
//! descriptor has its own list of requests in flight, and a reply written
//! to another descriptor fails with `ENOENT` while the request stays in
//! flight for ever [src: Linux v6.12 `fs/fuse/dev.c`, `fuse_dev_do_read`
//! and `fuse_dev_do_write`; run on Linux 7.0.0-15 on the rig by
//! `tests/kernel_facts.rs`, 2026-11-19]. A reply therefore
//! always goes to the [`Transport`] that `recv` returned its request
//! from, also when another thread writes it later.

/// A failure of the channel to the kernel.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// The session is gone: the mount was unmounted or aborted
    /// (`ENODEV`). The request loop ends.
    #[error("the FUSE session is gone")]
    SessionGone,
    /// The kernel does not have this request in flight on this
    /// descriptor (`ENOENT`): it was answered, interrupted, sent again
    /// after a resend notification, or read from another descriptor.
    /// Nothing was delivered.
    #[error("the kernel has no such request in flight on this descriptor")]
    NotInFlight,
    /// Any other failure of a read or write.
    #[error("FUSE transport: {0}")]
    Io(#[from] std::io::Error),
}

/// One channel to the kernel: for `/dev/fuse`, one cloned descriptor.
///
/// `recv` and `send` may be called from different threads at once: a
/// parked READ is answered by the thread that completes its fetch.
///
/// There is no way to wake a thread blocked in `recv`. A process that
/// wants its request threads to stop exits; what they had read and not
/// answered is sent again by the kernel when the holder asks
/// (`hr_snapfs::daemon`, "Drain").
pub trait Transport: Send + Sync {
    /// Block until a request arrives and copy it into `buffer`, which is
    /// at least `abi::MIN_READ_BUFFER` bytes. Returns its length.
    /// `EINTR` and `ENOENT` (a request interrupted before it was read)
    /// are retried inside.
    fn recv(&self, buffer: &mut [u8]) -> Result<usize, TransportError>;

    /// Write one reply or notification, given as parts that are sent
    /// with one vectored write: header, then payload slices that may
    /// point into mapped store files. A reply must be sent on the
    /// transport its request was received from.
    fn send(&self, parts: &[&[u8]]) -> Result<(), TransportError>;
}

/// Per-thread scratch memory of a request thread, allocated once at
/// thread start so that the hot path allocates nothing.
#[derive(Debug)]
pub struct ThreadBuffers {
    /// The request buffer: `abi::MIN_READ_BUFFER` at least.
    pub request: Vec<u8>,
    /// The reply buffer: header plus `abi::MAX_REPLY_PAYLOAD`. A READ is
    /// decoded straight into it (`hr_store::BlobSnapshot::read_range`),
    /// so there is no buffer that holds a whole blob.
    pub reply: Vec<u8>,
}

impl ThreadBuffers {
    /// Buffers of the standard sizes.
    #[must_use]
    pub fn new() -> ThreadBuffers {
        ThreadBuffers {
            request: vec![0; crate::abi::MIN_READ_BUFFER],
            reply: Vec::with_capacity(crate::abi::OUT_HEADER_LEN + crate::abi::MAX_REPLY_PAYLOAD),
        }
    }
}

impl Default for ThreadBuffers {
    fn default() -> ThreadBuffers {
        ThreadBuffers::new()
    }
}
