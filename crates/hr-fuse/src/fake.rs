//! A fake kernel.
//!
//! [`FakeKernel`] is the kernel end of a session with several cloned
//! descriptors; each [`FakeDescriptor`] is a [`Transport`] whose other
//! end is the test. Requests are queued in the real wire encoding and
//! replies are collected, so everything from decoding to the reply bytes
//! is tested on macOS exactly as it runs on Linux.
//!
//! It keeps the two kernel rules the handover depends on
//! ([`crate::transport`]):
//!
//! - one queue of pending requests for all descriptors, and one list of
//!   requests in flight per descriptor: a reply written to a descriptor
//!   that did not read the request fails with
//!   [`TransportError::NotInFlight`] and the request stays in flight;
//! - a `FUSE_NOTIFY_RESEND` written to any descriptor moves every request
//!   in flight, on every descriptor, back to the head of the pending
//!   queue with [`abi::UNIQUE_RESEND`] set in its `unique`.
//!
//! Both were run against Linux 7.0 on the rig (`tests/kernel_facts.rs`).
//!
//! What it cannot show is what the kernel does with the replies (caching,
//! timeouts): that needs the VM.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use crate::abi::{self, InHeader, Opcode, OutHeader};
use crate::transport::{Transport, TransportError};

/// One reply the core wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeReply {
    /// The reply header.
    pub header: OutHeader,
    /// The payload after the header.
    pub payload: Vec<u8>,
    /// The descriptor it was written to.
    pub descriptor: usize,
}

/// The fake kernel end of a session.
#[derive(Debug)]
pub struct FakeKernel {
    state: Mutex<FakeState>,
    wake: Condvar,
}

#[derive(Debug, Default)]
struct FakeState {
    pending: VecDeque<Vec<u8>>,
    /// Requests in flight per descriptor, by `unique` as it was read.
    in_flight: Vec<BTreeMap<u64, Vec<u8>>>,
    replies: Vec<FakeReply>,
    notifications: Vec<OutHeader>,
    rejected: u64,
    resends: u64,
    next_unique: u64,
    closed: bool,
}

/// One cloned descriptor of a [`FakeKernel`].
#[derive(Debug, Clone)]
pub struct FakeDescriptor {
    kernel: Arc<FakeKernel>,
    index: usize,
}

impl FakeKernel {
    /// A session with `descriptors` cloned descriptors and no request
    /// queued.
    #[must_use]
    pub fn new(descriptors: usize) -> Arc<FakeKernel> {
        let state = FakeState {
            in_flight: (0..descriptors.max(1)).map(|_| BTreeMap::new()).collect(),
            ..FakeState::default()
        };
        Arc::new(FakeKernel { state: Mutex::new(state), wake: Condvar::new() })
    }

    fn lock(&self) -> MutexGuard<'_, FakeState> {
        // A test that panicked while holding the lock has failed already.
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The descriptor with this index, as a transport. Indexes past the
    /// last wrap around.
    #[must_use]
    pub fn descriptor(self: &Arc<Self>, index: usize) -> FakeDescriptor {
        let count = self.lock().in_flight.len();
        FakeDescriptor { kernel: Arc::clone(self), index: index % count }
    }

    /// The same, as the trait object a request loop takes.
    #[must_use]
    pub fn transport(self: &Arc<Self>, index: usize) -> Arc<dyn Transport> {
        Arc::new(self.descriptor(index))
    }

    /// Queue a request with the given opcode, node and body (the bytes
    /// after the header). Returns its `unique`.
    pub fn request(&self, opcode: Opcode, nodeid: u64, body: &[u8]) -> u64 {
        let mut state = self.lock();
        state.next_unique += 1;
        let unique = state.next_unique;
        let len = u32::try_from(abi::IN_HEADER_LEN + body.len()).unwrap_or(u32::MAX);
        let header = InHeader { len, opcode, unique, nodeid, uid: 0, gid: 0, pid: 1 };
        let mut request = header.encode().to_vec();
        request.extend_from_slice(body);
        state.pending.push_back(request);
        self.wake.notify_one();
        unique
    }

    /// Queue a LOOKUP of `name` in `parent`.
    pub fn lookup(&self, parent: u64, name: &[u8]) -> u64 {
        let mut body = name.to_vec();
        body.push(0);
        self.request(Opcode::Lookup, parent, &body)
    }

    /// The reply to a request, once it was accepted. `unique` is the one
    /// [`FakeKernel::request`] returned; a reply to the request as it was
    /// sent again counts.
    #[must_use]
    pub fn reply(&self, unique: u64) -> Option<FakeReply> {
        let key = abi::request_key(unique);
        self.lock()
            .replies
            .iter()
            .find(|reply| abi::request_key(reply.header.unique) == key)
            .cloned()
    }

    /// Number of replies accepted so far.
    #[must_use]
    pub fn reply_count(&self) -> usize {
        self.lock().replies.len()
    }

    /// Replies refused because their request was not in flight on the
    /// descriptor they were written to.
    #[must_use]
    pub fn rejected(&self) -> u64 {
        self.lock().rejected
    }

    /// Requests read and not answered, over all descriptors.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.lock().in_flight.iter().map(BTreeMap::len).sum()
    }

    /// Requests queued and not yet read.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.lock().pending.len()
    }

    /// Resend notifications received.
    #[must_use]
    pub fn resends(&self) -> u64 {
        self.lock().resends
    }

    /// Every other notification received, in order.
    #[must_use]
    pub fn notifications(&self) -> Vec<OutHeader> {
        self.lock().notifications.clone()
    }

    /// End the session: `recv` returns `SessionGone` once the queue is
    /// empty.
    pub fn close(&self) {
        self.lock().closed = true;
        self.wake.notify_all();
    }
}

impl Transport for FakeDescriptor {
    fn recv(&self, buffer: &mut [u8]) -> Result<usize, TransportError> {
        let mut state = self.kernel.lock();
        loop {
            if let Some(request) = state.pending.pop_front() {
                let len = request.len();
                let target = buffer.get_mut(..len).ok_or_else(|| {
                    TransportError::Io(std::io::Error::other("request buffer is too small"))
                })?;
                target.copy_from_slice(&request);
                if let Some(header) = InHeader::parse(&request)
                    && header.opcode.expects_reply()
                {
                    state.in_flight[self.index].insert(header.unique, request);
                }
                return Ok(len);
            }
            if state.closed {
                return Err(TransportError::SessionGone);
            }
            state = self.kernel.wake.wait(state).map_err(|_| TransportError::SessionGone)?;
        }
    }

    fn send(&self, parts: &[&[u8]]) -> Result<(), TransportError> {
        let whole: Vec<u8> = parts.concat();
        let header = OutHeader::parse(&whole)
            .filter(|header| header.len as usize == whole.len())
            .ok_or_else(|| {
            TransportError::Io(std::io::Error::other("reply length does not match its header"))
        })?;
        let mut state = self.kernel.lock();
        if header.unique == 0 {
            if header.error == abi::notify::RESEND {
                state.resends += 1;
                let mut again: Vec<Vec<u8>> = Vec::new();
                for list in &mut state.in_flight {
                    again.extend(std::mem::take(list).into_values());
                }
                // The kernel puts them before what is pending and not
                // yet read, in the order of its lists.
                for mut request in again.into_iter().rev() {
                    if let Some(old) = InHeader::parse(&request) {
                        let unique = old.unique | abi::UNIQUE_RESEND;
                        request[8..16].copy_from_slice(&unique.to_le_bytes());
                    }
                    state.pending.push_front(request);
                }
                self.kernel.wake.notify_all();
            } else {
                state.notifications.push(header);
            }
            return Ok(());
        }
        if state.in_flight[self.index].remove(&header.unique).is_none() {
            state.rejected += 1;
            return Err(TransportError::NotInFlight);
        }
        state.replies.push(FakeReply {
            header,
            payload: whole[abi::OUT_HEADER_LEN..].to_vec(),
            descriptor: self.index,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::Errno;

    #[test]
    fn requests_arrive_in_order_and_replies_are_checked() {
        let kernel = FakeKernel::new(1);
        let fd = kernel.descriptor(0);
        let first = kernel.lookup(1, b"v1-1000-1000");
        let second = kernel.request(Opcode::Getattr, 1, &[0; 16]);
        let mut buffer = vec![0u8; abi::MIN_READ_BUFFER];
        let len = fd.recv(&mut buffer).unwrap();
        let header = InHeader::parse(&buffer[..len]).unwrap();
        assert_eq!((header.unique, header.opcode), (first, Opcode::Lookup));
        assert_eq!(&buffer[abi::IN_HEADER_LEN..len], b"v1-1000-1000\0");

        fd.send(&[&OutHeader::error(first, Errno::ENOENT).encode()]).unwrap();
        assert_eq!(kernel.reply(first).unwrap().header.error, -2);
        assert!(kernel.reply(second).is_none());
        // A second reply to one request finds nothing in flight.
        let twice = fd.send(&[&OutHeader::error(first, Errno::ENOENT).encode()]);
        assert!(matches!(twice, Err(TransportError::NotInFlight)));
        // A reply whose header lies about its length is a defect in the core.
        assert!(matches!(
            fd.send(&[&OutHeader::ok(second, 8).encode()]),
            Err(TransportError::Io(_))
        ));

        kernel.close();
        fd.recv(&mut buffer).unwrap();
        assert!(matches!(fd.recv(&mut buffer), Err(TransportError::SessionGone)));
    }

    #[test]
    fn a_reply_is_accepted_only_where_its_request_was_read() {
        let kernel = FakeKernel::new(3);
        let unique = kernel.request(Opcode::Read, 9, &[0; 40]);
        let forget = kernel.request(Opcode::Forget, 9, &[0; 8]);
        let mut buffer = vec![0u8; abi::MIN_READ_BUFFER];
        kernel.descriptor(2).recv(&mut buffer).unwrap();
        // A message without a reply is never in flight.
        kernel.descriptor(2).recv(&mut buffer).unwrap();
        assert_eq!(kernel.in_flight(), 1);
        assert!(kernel.reply(forget).is_none());

        let reply = OutHeader::error(unique, Errno::EIO).encode();
        for wrong in [0, 1] {
            let sent = kernel.descriptor(wrong).send(&[&reply]);
            assert!(matches!(sent, Err(TransportError::NotInFlight)));
        }
        assert_eq!((kernel.rejected(), kernel.in_flight()), (2, 1));
        kernel.descriptor(2).send(&[&reply]).unwrap();
        assert_eq!(kernel.reply(unique).unwrap().descriptor, 2);
        assert_eq!(kernel.in_flight(), 0);
    }

    #[test]
    fn a_resend_returns_every_request_in_flight_to_the_one_queue() {
        let kernel = FakeKernel::new(2);
        let first = kernel.request(Opcode::Read, 9, &[0; 40]);
        let second = kernel.lookup(1, b"a");
        let mut buffer = vec![0u8; abi::MIN_READ_BUFFER];
        kernel.descriptor(0).recv(&mut buffer).unwrap();
        kernel.descriptor(1).recv(&mut buffer).unwrap();

        kernel.descriptor(1).send(&[&abi::resend_notification()]).unwrap();
        assert_eq!((kernel.resends(), kernel.in_flight(), kernel.pending()), (1, 0, 2));
        // The old reply no longer finds its request.
        let stale = kernel.descriptor(0).send(&[&OutHeader::error(first, Errno::EIO).encode()]);
        assert!(matches!(stale, Err(TransportError::NotInFlight)));

        // Either descriptor may read either request now.
        for _ in 0..2 {
            let len = kernel.descriptor(1).recv(&mut buffer).unwrap();
            let header = InHeader::parse(&buffer[..len]).unwrap();
            assert_ne!(header.unique & abi::UNIQUE_RESEND, 0);
            kernel
                .descriptor(1)
                .send(&[&OutHeader::error(header.unique, Errno::EIO).encode()])
                .unwrap();
        }
        assert!(kernel.reply(first).is_some() && kernel.reply(second).is_some());
        // Other notifications are only recorded.
        let inval = OutHeader { len: 16, error: abi::notify::INVAL_ENTRY, unique: 0 };
        kernel.descriptor(0).send(&[&inval.encode()]).unwrap();
        assert_eq!(kernel.notifications(), [inval]);
    }
}
