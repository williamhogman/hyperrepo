//! The descriptor holder: what keeps the FUSE session alive.
//!
//! `hr-holder` opens `/dev/fuse`, mounts, completes INIT, clones one
//! descriptor per request thread and keeps them and the node table memory
//! for as long as the node is up. `snapfs` connects to the holder's
//! socket and receives duplicates of the descriptors; it can die and be
//! replaced without the kernel noticing more than a pause (architecture,
//! section 5.7; decision `descriptor-holder-keeps-the-fuse-session`,
//! spike S3).
//!
//! ## The rule everything here follows
//!
//! The kernel accepts a reply only on the descriptor the request was read
//! from, and `FUSE_NOTIFY_RESEND` puts every request that was read and
//! not answered, on any descriptor, back in the one queue all descriptors
//! read from ([`crate::transport`]). So:
//!
//! - **No request that expects a reply ever crosses the socket.** The
//!   holder does not hand parked requests to snapfs, and snapfs does not
//!   hand them back. Whoever takes over writes the resend notification
//!   and reads the requests again, on its own descriptors.
//! - **Whoever answers a request answers on the descriptor it read it
//!   from.** The holder's own replies (IOCTL, STATFS, FLUSH, `EIO` at
//!   the bound) carry the descriptor index. `hr-holder` reads on one
//!   descriptor of its own, which no snapfs ever gets: every descriptor
//!   reads the one queue, and a descriptor of its own can be
//!   non-blocking without changing how snapfs reads (the flag belongs to
//!   the open file, which duplicates share).
//! - What does cross is what has no reply (FORGET, BATCH_FORGET) and
//!   what the kernel does not carry: how long each unanswered request has
//!   waited.
//!
//! ## Handover protocol
//!
//! The holder listens on `<run>/holder.sock`, a `SOCK_SEQPACKET` Unix
//! socket, mode 0600. One snapfs is attached at a time; a second
//! connection is refused while the first is alive. Every packet starts
//! with a `u32le` kind.
//!
//! | Kind | Direction | Body | Descriptors (`SCM_RIGHTS`) |
//! | --- | --- | --- | --- |
//! | 1 `Hello` | holder to snapfs | [`Handover`], encoded as below | the node table memfd, then one FUSE descriptor per thread |
//! | 2 `Forget` | holder to snapfs | one FORGET or BATCH_FORGET message, verbatim | none |
//! | 3 `Ages` | either | [`RequestAge`] list: `u32le` count, then `key:u64le age_ms:u32le` each; at most [`MAX_AGES`] per packet, any number of packets | none |
//! | 4 `HandoverEnd` | holder to snapfs | `u32le` count of `Forget` packets sent | none |
//! | 5 `Serving` | snapfs to holder | empty: snapfs has written the resend notification and now reads the descriptors | none |
//! | 6 `Counters` | snapfs to holder, then holder to snapfs | empty request; the reply is `name_len:u8 name value:u64le` per counter | none |
//! | 7 `Release` | snapfs to holder | empty: a planned restart follows; the `Ages` packets before it list the READs snapfs left unanswered | none |
//!
//! `Hello` body, little-endian, at least [`HELLO_MIN_LEN`] bytes; a
//! receiver ignores what follows them: protocol major version `u32` (1),
//! session generation `u64`, FUSE minor `u32`, flags `u64`, max_read
//! `u32`, max_pages `u16`, max_background `u16`, congestion_threshold
//! `u16`, thread count `u16`, node table reservation in bytes `u64`,
//! park timeout in milliseconds `u32`.
//!
//! Compatibility. The holder outlives every snapfs upgrade, so this is
//! the one protocol of a node with guaranteed version skew. A field may
//! be appended to `Hello`; counters are named, not positional; an unknown
//! packet kind from the holder is ignored by snapfs. A change that this
//! cannot carry is a new major version, and so is a new layout version of
//! the node table: both are a **session change**. They need the node's
//! worktrees unmounted and the holder restarted, like a holder upgrade.
//!
//! ## States
//!
//! - **Attached.** The holder reads nothing from the FUSE descriptors.
//! - **Detached.** Entered at holder start and when the snapfs
//!   connection closes, with or without `Release`. On a close the holder
//!   writes `FUSE_NOTIFY_RESEND`; at start nothing was read yet, so
//!   nothing is asked back. It then reads. It answers IOCTL with
//!   `ENOTTY`, STATFS with [`crate::abi::statfs_reply`] and FLUSH with
//!   `ENOSYS` (what snapfs answers: [`crate::abi::FLUSH`]), keeps FORGET
//!   and BATCH_FORGET without a bound, and parks every other request:
//!   it remembers the request's key, descriptor and first-seen time, not
//!   its bytes. A request parked for the park timeout gets `EIO`, on its
//!   descriptor. An INTERRUPT whose target is parked ends the target with
//!   `EINTR`.
//! - **Handing over.** A new snapfs connected: the holder stops reading,
//!   sends `Hello`, every kept forget, the ages of what it holds parked
//!   and `HandoverEnd`, forgets the parked requests, and returns to
//!   Attached on `Serving`. Before `Serving` snapfs writes the resend
//!   notification once; the kernel then sends the parked requests again
//!   and snapfs reads them on its own descriptors. A snapfs that goes
//!   away before `Serving` is a close like any other, and the forgets it
//!   was sent are kept for the next one
//!   ([`HolderCore::restore_forgets`]).
//!
//! The holder acts on a closed connection, never on `Release` alone: a
//! request thread of the leaving snapfs may read a request until the
//! process is gone, and only a resend after that is sure to return it.
//!
//! ## The bound across hops
//!
//! A request must fail with `EIO` one park timeout after it was first
//! read, however many processes it passed through (INV-FAIL-CLOSED asks
//! for a bounded wait). The holder is the memory: it keeps the first-seen
//! time of every key it parked or was told of in an `Ages` packet, for
//! twice the park timeout, and a request that comes back after a resend
//! keeps its first time. Across orderly handovers the bound is exact.
//! After a snapfs crash the holder first sees a READ when the kernel
//! resends it, so the worst case is two park timeouts; a crash loop
//! cannot stretch it further.
//!
//! The kernel's own request timeout stays off: it aborts the connection.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hr_common::{Counter, Counters};

use crate::FuseError;
use crate::abi::{self, Errno, InHeader, Opcode, OutHeader};
use crate::session::Negotiated;

/// Major version of the handover protocol.
pub const HANDOVER_VERSION: u32 = 1;

/// Length of the `Hello` body this build writes, and the least a reader
/// accepts.
pub const HELLO_MIN_LEN: usize = 48;

/// Most entries in one `Ages` packet.
pub const MAX_AGES: usize = 8192;

/// Most FUSE descriptors a `Hello` can carry: the kernel passes at most
/// 253 descriptors with one message (`SCM_MAX_FD`), and the node table
/// memfd is one of them.
pub const MAX_THREADS: u16 = 252;

/// Largest packet of the protocol: a full `Ages` packet. A `Forget`
/// carries one FUSE message of at most `abi::MIN_READ_BUFFER` bytes.
pub const MAX_PACKET_LEN: usize = 4 + 4 + MAX_AGES * 12;

/// Packet kinds of the handover protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum PacketKind {
    /// See the module table.
    Hello = 1,
    /// See the module table.
    Forget = 2,
    /// See the module table.
    Ages = 3,
    /// See the module table.
    HandoverEnd = 4,
    /// See the module table.
    Serving = 5,
    /// See the module table.
    Counters = 6,
    /// See the module table.
    Release = 7,
}

impl PacketKind {
    /// The kind for the first four bytes of a packet. `None` is a kind
    /// of a newer peer: ignored, not an error.
    #[must_use]
    pub const fn from_u32(raw: u32) -> Option<PacketKind> {
        match raw {
            1 => Some(PacketKind::Hello),
            2 => Some(PacketKind::Forget),
            3 => Some(PacketKind::Ages),
            4 => Some(PacketKind::HandoverEnd),
            5 => Some(PacketKind::Serving),
            6 => Some(PacketKind::Counters),
            7 => Some(PacketKind::Release),
            _ => None,
        }
    }
}

/// One packet: the kind, then the body.
#[must_use]
pub fn packet(kind: PacketKind, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(kind as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Split a packet into its kind and body. The kind is `None` for a
/// packet of a newer peer, which the receiver ignores.
pub fn split_packet(packet: &[u8]) -> Result<(Option<PacketKind>, &[u8]), FuseError> {
    let (kind, body) =
        packet.split_first_chunk::<4>().ok_or_else(|| bad("packet", "shorter than a kind"))?;
    Ok((PacketKind::from_u32(u32::from_le_bytes(*kind)), body))
}

/// The body of `Hello`: what a snapfs needs to serve an existing session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handover {
    /// Changes when the holder makes a new FUSE session. Overlays over an
    /// older generation are dead and are never mounted over again.
    pub session: u64,
    /// The result of INIT.
    pub negotiated: Negotiated,
    /// Number of FUSE descriptors that follow the node table memfd.
    pub threads: u16,
    /// The address space reserved for the node table, fixed for the
    /// session. How much of it is in use is the memfd's size, which
    /// snapfs reads from the descriptor: the holder never tracks it.
    pub node_table_reserve: u64,
    /// The park timeout of the session, in milliseconds: snapfs bounds a
    /// parked READ by the same number the holder uses.
    pub park_timeout_ms: u32,
}

fn bad(what: &'static str, detail: &str) -> FuseError {
    FuseError::Malformed { what, detail: detail.to_owned() }
}

impl Handover {
    /// Encode the body of `Hello`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let n = &self.negotiated;
        let mut out = Vec::with_capacity(HELLO_MIN_LEN);
        out.extend_from_slice(&HANDOVER_VERSION.to_le_bytes());
        out.extend_from_slice(&self.session.to_le_bytes());
        out.extend_from_slice(&n.minor.to_le_bytes());
        out.extend_from_slice(&n.flags.to_le_bytes());
        out.extend_from_slice(&n.max_read.to_le_bytes());
        out.extend_from_slice(&n.max_pages.to_le_bytes());
        out.extend_from_slice(&n.max_background.to_le_bytes());
        out.extend_from_slice(&n.congestion_threshold.to_le_bytes());
        out.extend_from_slice(&self.threads.to_le_bytes());
        out.extend_from_slice(&self.node_table_reserve.to_le_bytes());
        out.extend_from_slice(&self.park_timeout_ms.to_le_bytes());
        out
    }

    /// Decode the body of `Hello`. Refuses another major version; ignores
    /// bytes after the fields it knows.
    pub fn decode(body: &[u8]) -> Result<Handover, FuseError> {
        if body.len() < 4 {
            return Err(bad("holder hello", "shorter than a version"));
        }
        let u16_at = |at: usize| u16::from_le_bytes([body[at], body[at + 1]]);
        let u32_at = |at: usize| u32::from(u16_at(at)) | (u32::from(u16_at(at + 2)) << 16);
        let u64_at = |at: usize| u64::from(u32_at(at)) | (u64::from(u32_at(at + 4)) << 32);
        if u32_at(0) != HANDOVER_VERSION {
            return Err(FuseError::Unsupported(format!(
                "holder protocol version {}: a session change is needed",
                u32_at(0)
            )));
        }
        if body.len() < HELLO_MIN_LEN {
            return Err(bad("holder hello", "shorter than version 1"));
        }
        Ok(Handover {
            session: u64_at(4),
            negotiated: Negotiated {
                minor: u32_at(12),
                flags: u64_at(16),
                max_read: u32_at(24),
                max_pages: u16_at(28),
                max_background: u16_at(30),
                congestion_threshold: u16_at(32),
            },
            threads: u16_at(34),
            node_table_reserve: u64_at(36),
            park_timeout_ms: u32_at(44),
        })
    }
}

/// How long one unanswered request has waited: an entry of an `Ages`
/// packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestAge {
    /// [`abi::request_key`] of the request.
    pub key: u64,
    /// Milliseconds since it was first read by any process, saturated.
    pub age_ms: u32,
}

/// Encode the body of one `Ages` packet. `ages` holds at most
/// [`MAX_AGES`] entries; the caller splits a longer list.
#[must_use]
pub fn encode_ages(ages: &[RequestAge]) -> Vec<u8> {
    let ages = &ages[..ages.len().min(MAX_AGES)];
    let mut out = Vec::with_capacity(4 + ages.len() * 12);
    out.extend_from_slice(&u32::try_from(ages.len()).unwrap_or(u32::MAX).to_le_bytes());
    for age in ages {
        out.extend_from_slice(&age.key.to_le_bytes());
        out.extend_from_slice(&age.age_ms.to_le_bytes());
    }
    out
}

/// Decode the body of one `Ages` packet.
pub fn decode_ages(body: &[u8]) -> Result<Vec<RequestAge>, FuseError> {
    let (count, entries) =
        body.split_first_chunk::<4>().ok_or_else(|| bad("ages", "shorter than a count"))?;
    let count = u32::from_le_bytes(*count) as usize;
    let (chunks, rest) = entries.as_chunks::<12>();
    if count > MAX_AGES || chunks.len() != count || !rest.is_empty() {
        return Err(bad("ages", "length does not match the count"));
    }
    Ok(chunks
        .iter()
        .map(|chunk| {
            let (key, age) = chunk.split_at(8);
            let mut key_bytes = [0u8; 8];
            key_bytes.copy_from_slice(key);
            RequestAge {
                key: u64::from_le_bytes(key_bytes),
                age_ms: u32::from_le_bytes([age[0], age[1], age[2], age[3]]),
            }
        })
        .collect())
}

/// Encode the reply to `Counters`: every counter by name, so that a
/// snapfs of another build reads what it knows and skips the rest.
#[must_use]
pub fn encode_counters(counters: &Counters) -> Vec<u8> {
    let mut out = Vec::new();
    for (counter, value) in counters.snapshot() {
        let name = counter.name().as_bytes();
        // Counter names are short ASCII identifiers.
        out.push(u8::try_from(name.len()).unwrap_or(u8::MAX));
        out.extend_from_slice(&name[..name.len().min(usize::from(u8::MAX))]);
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// Decode the reply to `Counters` into names and values. A name this
/// build does not know is returned like any other; the caller decides.
pub fn decode_counters(mut body: &[u8]) -> Result<Vec<(String, u64)>, FuseError> {
    let mut out = Vec::new();
    while let Some((&len, rest)) = body.split_first() {
        let len = usize::from(len);
        let (name, rest) =
            rest.split_at_checked(len).ok_or_else(|| bad("counters", "cut inside a name"))?;
        let (value, rest) =
            rest.split_first_chunk::<8>().ok_or_else(|| bad("counters", "cut inside a value"))?;
        let name = std::str::from_utf8(name).map_err(|_| bad("counters", "name is not UTF-8"))?;
        out.push((name.to_owned(), u64::from_le_bytes(*value)));
        body = rest;
    }
    Ok(out)
}

/// The holder's command line. Every number is required: the holder has
/// no defaults and reads no configuration file, so the one home of these
/// numbers is the `snapfs` section of the node's configuration, rendered
/// by `hr_api::Config::holder_args` (`hr holder-args`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderArgs {
    /// `--run-dir`: the run directory; the mount is `<run>/snap`, the
    /// socket `<run>/holder.sock`.
    pub run_dir: PathBuf,
    /// `--threads`: FUSE descriptors to clone, one per request thread.
    pub threads: u16,
    /// `--max-background`: sent in INIT.
    pub max_background: u16,
    /// `--congestion-threshold`: sent in INIT.
    pub congestion_threshold: u16,
    /// `--park-timeout-ms`: how long a request may stay unanswered.
    pub park_timeout: Duration,
    /// `--node-table-reserve`: bytes of address space for the node table.
    pub node_table_reserve: u64,
}

impl HolderArgs {
    /// The usage line.
    pub const USAGE: &'static str = "usage: hr-holder --run-dir <dir> --threads <n> --max-background <n> \
         --congestion-threshold <n> --park-timeout-ms <n> --node-table-reserve <bytes>";

    /// Parse the arguments after the program name. An unknown, repeated
    /// or missing argument is an error: nothing is defaulted.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<HolderArgs, String> {
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        let mut args = args.into_iter();
        while let Some(name) = args.next() {
            let value = args.next().ok_or_else(|| format!("{name} needs a value"))?;
            if values.insert(name.clone(), value).is_some() {
                return Err(format!("{name} given twice"));
            }
        }
        let mut take = |name: &str| values.remove(name).ok_or_else(|| format!("{name} is missing"));
        fn number<T: std::str::FromStr>(name: &str, text: &str) -> Result<T, String> {
            text.parse().map_err(|_| format!("{name}: {text:?} is not a number in range"))
        }
        let parsed = HolderArgs {
            run_dir: PathBuf::from(take("--run-dir")?),
            threads: number("--threads", &take("--threads")?)?,
            max_background: number("--max-background", &take("--max-background")?)?,
            congestion_threshold: number(
                "--congestion-threshold",
                &take("--congestion-threshold")?,
            )?,
            park_timeout: Duration::from_millis(number(
                "--park-timeout-ms",
                &take("--park-timeout-ms")?,
            )?),
            node_table_reserve: number("--node-table-reserve", &take("--node-table-reserve")?)?,
        };
        if let Some(unknown) = values.keys().next() {
            return Err(format!("unknown argument {unknown}"));
        }
        if parsed.threads == 0 || !parsed.run_dir.is_absolute() {
            return Err("--threads must be at least 1 and --run-dir absolute".to_owned());
        }
        if parsed.threads > MAX_THREADS {
            return Err(format!(
                "--threads is at most {MAX_THREADS}: one handover message carries every descriptor"
            ));
        }
        Ok(parsed)
    }
}

/// What the holder does with one request it read while detached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HolderAction {
    /// Write this reply now, on the descriptor the request was read from
    /// (IOCTL, STATFS, FLUSH).
    Reply(Vec<u8>),
    /// Write this reply on descriptor `descriptor`: the `EINTR` that ends
    /// a parked request an INTERRUPT named. The INTERRUPT itself has no
    /// reply.
    ReplyOn {
        /// Index of the descriptor the parked request was read from.
        descriptor: u16,
        /// The reply.
        reply: [u8; abi::OUT_HEADER_LEN],
    },
    /// The request is parked: nothing to write.
    Parked,
    /// A FORGET or BATCH_FORGET was kept for the next snapfs.
    Kept,
    /// Nothing to send and nothing to keep.
    Nothing,
}

/// One reply the holder owes at the bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expired {
    /// Index of the descriptor the request was read from.
    pub descriptor: u16,
    /// The `EIO` reply.
    pub reply: [u8; abi::OUT_HEADER_LEN],
}

/// What the holder sends a snapfs that takes over.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HandoverBatch {
    /// FORGET and BATCH_FORGET messages, oldest first, verbatim.
    pub forgets: Vec<Vec<u8>>,
    /// The age of every request the holder had parked. The kernel sends
    /// them again when snapfs writes the resend notification.
    pub ages: Vec<RequestAge>,
}

impl HandoverBatch {
    /// The packets of a handover, in the order they are sent: `Hello`
    /// (the caller attaches the descriptors to it), one `Forget` per kept
    /// message, the ages in `Ages` packets of at most [`MAX_AGES`], and
    /// `HandoverEnd` with the number of `Forget` packets.
    #[must_use]
    pub fn packets(&self, hello: &Handover) -> Vec<Vec<u8>> {
        let mut out = Vec::with_capacity(2 + self.forgets.len() + self.ages.len() / MAX_AGES + 1);
        out.push(packet(PacketKind::Hello, &hello.encode()));
        out.extend(self.forgets.iter().map(|forget| packet(PacketKind::Forget, forget)));
        out.extend(
            self.ages.chunks(MAX_AGES).map(|ages| packet(PacketKind::Ages, &encode_ages(ages))),
        );
        let count = u32::try_from(self.forgets.len()).unwrap_or(u32::MAX);
        out.push(packet(PacketKind::HandoverEnd, &count.to_le_bytes()));
        out
    }
}

/// The snapfs side of a handover: fed every packet from `Hello` on, it
/// collects what the holder sends until `HandoverEnd`.
#[derive(Debug, Default)]
pub struct HandoverReader {
    hello: Option<Handover>,
    batch: HandoverBatch,
}

impl HandoverReader {
    /// A reader that has seen nothing.
    #[must_use]
    pub fn new() -> HandoverReader {
        HandoverReader::default()
    }

    /// Take one packet. Returns the handover once `HandoverEnd` arrived.
    /// The first packet must be `Hello`; a kind this build does not know
    /// is ignored; a `HandoverEnd` whose count differs from the `Forget`
    /// packets received means one was lost and is an error.
    pub fn on_packet(
        &mut self,
        packet: &[u8],
    ) -> Result<Option<(Handover, HandoverBatch)>, FuseError> {
        let (kind, body) = split_packet(packet)?;
        let Some(hello) = self.hello else {
            if kind != Some(PacketKind::Hello) {
                return Err(bad("handover", "the first packet is not Hello"));
            }
            self.hello = Some(Handover::decode(body)?);
            return Ok(None);
        };
        match kind {
            Some(PacketKind::Forget) => self.batch.forgets.push(body.to_vec()),
            Some(PacketKind::Ages) => self.batch.ages.extend(decode_ages(body)?),
            Some(PacketKind::HandoverEnd) => {
                let count = body
                    .first_chunk::<4>()
                    .map(|count| u32::from_le_bytes(*count))
                    .ok_or_else(|| bad("handover end", "shorter than a count"))?;
                if count as usize != self.batch.forgets.len() {
                    return Err(bad("handover end", "a Forget packet was lost"));
                }
                return Ok(Some((hello, std::mem::take(&mut self.batch))));
            }
            Some(PacketKind::Hello) => return Err(bad("handover", "a second Hello")),
            Some(PacketKind::Serving | PacketKind::Counters | PacketKind::Release) | None => {}
        }
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy)]
struct Parked {
    descriptor: u16,
    unique: u64,
}

/// The holder's logic while detached, free of system calls so that it is
/// tested on any OS with the fake kernel.
#[derive(Debug)]
pub struct HolderCore {
    park_timeout: Duration,
    /// Requests read and not answered, by key.
    parked: BTreeMap<u64, Parked>,
    /// First-seen time by key: of parked requests, and of requests a
    /// snapfs holds or held, kept for twice the park timeout.
    first_seen: BTreeMap<u64, Instant>,
    forgets: Vec<Vec<u8>>,
    counters: Counters,
}

impl HolderCore {
    /// A holder with nothing parked.
    #[must_use]
    pub fn new(park_timeout: Duration) -> HolderCore {
        HolderCore {
            park_timeout,
            parked: BTreeMap::new(),
            first_seen: BTreeMap::new(),
            forgets: Vec::new(),
            counters: Counters::new(),
        }
    }

    /// Decide what to do with a request read at `now` from the descriptor
    /// with index `descriptor`.
    pub fn on_request(&mut self, descriptor: u16, request: &[u8], now: Instant) -> HolderAction {
        let Some(header) = InHeader::parse(request) else { return HolderAction::Nothing };
        match header.opcode {
            Opcode::Forget | Opcode::BatchForget => {
                self.forgets.push(request.to_vec());
                self.counters.inc(Counter::HolderForgets);
                HolderAction::Kept
            }
            Opcode::Interrupt => {
                let target = abi::interrupt_target(request).map(abi::request_key);
                match target.and_then(|key| self.parked.remove(&key)) {
                    Some(parked) => HolderAction::ReplyOn {
                        descriptor: parked.descriptor,
                        reply: OutHeader::error(parked.unique, Errno::EINTR).encode(),
                    },
                    None => HolderAction::Nothing,
                }
            }
            Opcode::Ioctl => {
                self.counters.inc(Counter::HolderAnswered);
                HolderAction::Reply(OutHeader::error(header.unique, Errno::ENOTTY).encode().into())
            }
            Opcode::Statfs => {
                self.counters.inc(Counter::HolderAnswered);
                HolderAction::Reply(abi::statfs_reply(header.unique).into())
            }
            Opcode::Other(abi::FLUSH) => {
                self.counters.inc(Counter::HolderAnswered);
                HolderAction::Reply(OutHeader::error(header.unique, Errno::ENOSYS).encode().into())
            }
            _ => {
                let key = abi::request_key(header.unique);
                self.parked.insert(key, Parked { descriptor, unique: header.unique });
                self.first_seen.entry(key).or_insert(now);
                self.counters.inc(Counter::HolderParked);
                HolderAction::Parked
            }
        }
    }

    /// The `EIO` replies for every request whose first-seen time is a
    /// park timeout or more before `now`. The holder calls this on a
    /// timer and writes each reply on its descriptor.
    pub fn expire(&mut self, now: Instant) -> Vec<Expired> {
        let due: Vec<u64> = self
            .parked
            .keys()
            .copied()
            .filter(|key| self.age(*key, now) >= self.park_timeout)
            .collect();
        let mut expired = Vec::with_capacity(due.len());
        for key in due {
            if let Some(parked) = self.parked.remove(&key) {
                self.first_seen.remove(&key);
                self.counters.inc(Counter::HolderExpired);
                expired.push(Expired {
                    descriptor: parked.descriptor,
                    reply: OutHeader::error(parked.unique, Errno::EIO).encode(),
                });
            }
        }
        expired
    }

    /// The earliest instant at which [`HolderCore::expire`] has work, for
    /// the holder's `poll` timeout.
    #[must_use]
    pub fn next_expiry(&self) -> Option<Instant> {
        self.parked
            .keys()
            .filter_map(|key| self.first_seen.get(key))
            .min()
            .map(|first| *first + self.park_timeout)
    }

    /// A snapfs takes over: return what to send it and forget the parked
    /// requests. Their first-seen times are kept, so that a request that
    /// comes back after another resend keeps its bound.
    ///
    /// The ages are those of every key the holder knows, not only of
    /// the requests it has parked. The holder accepts a snapfs before it
    /// has read the queue again, so a snapfs that attaches right after
    /// another one drained finds few or no requests parked here; the
    /// READs the leaving snapfs named in its `Ages` packets are still on
    /// their way back from the kernel, and the new snapfs reads them
    /// itself. It must know their first time, or the bound across an
    /// orderly handover would start again. A key whose request was
    /// answered since costs twelve bytes and names nothing the new
    /// snapfs will read.
    pub fn begin_handover(&mut self, now: Instant) -> HandoverBatch {
        let ages = self
            .first_seen
            .iter()
            .map(|(key, first)| RequestAge {
                key: *key,
                age_ms: millis(now.saturating_duration_since(*first)),
            })
            .collect();
        self.parked.clear();
        self.counters.inc(Counter::HolderHandovers);
        HandoverBatch { forgets: std::mem::take(&mut self.forgets), ages }
    }

    /// A handover did not complete: the snapfs went away before
    /// `Serving`. Put the FORGET messages of its batch back, before any
    /// kept since, so that the next snapfs gets them. The parked requests
    /// of the batch need nothing: they are still in flight in the kernel
    /// and come back with the resend that follows.
    pub fn restore_forgets(&mut self, forgets: Vec<Vec<u8>>) {
        let later = std::mem::replace(&mut self.forgets, forgets);
        self.forgets.extend(later);
    }

    /// The `Ages` a leaving snapfs sent before `Release`: the READs it
    /// left unanswered. They will arrive after the next resend.
    pub fn on_ages(&mut self, ages: &[RequestAge], now: Instant) {
        for age in ages {
            let first = now.checked_sub(Duration::from_millis(u64::from(age.age_ms)));
            self.first_seen.entry(age.key).or_insert(first.unwrap_or(now));
        }
    }

    /// The snapfs connection closed at `now`: the holder is about to
    /// write the resend notification and read. Drops first-seen times
    /// older than twice the park timeout: their requests were answered or
    /// failed long ago.
    pub fn on_detach(&mut self, now: Instant) {
        let horizon = self.park_timeout * 2;
        self.first_seen.retain(|_, first| now.saturating_duration_since(*first) < horizon);
        self.counters.inc(Counter::HolderResends);
    }

    /// Number of requests parked now.
    #[must_use]
    pub fn parked(&self) -> usize {
        self.parked.len()
    }

    /// The holder's counters (`holder.*`).
    #[must_use]
    pub fn counters(&self) -> &Counters {
        &self.counters
    }

    fn age(&self, key: u64, now: Instant) -> Duration {
        self.first_seen
            .get(&key)
            .map_or(Duration::ZERO, |first| now.saturating_duration_since(*first))
    }
}

fn millis(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::fake::FakeKernel;
    use crate::transport::{Transport, TransportError};

    fn handover() -> Handover {
        Handover {
            session: 7,
            negotiated: Negotiated {
                minor: 44,
                flags: 0x00ff_0000_1234,
                max_read: 1 << 20,
                max_pages: 256,
                max_background: 256,
                congestion_threshold: 192,
            },
            threads: 12,
            node_table_reserve: 1 << 30,
            park_timeout_ms: 10_000,
        }
    }

    #[test]
    fn hello_round_trips_ignores_a_tail_and_refuses_another_major() {
        let handover = handover();
        let mut body = handover.encode();
        assert_eq!(body.len(), HELLO_MIN_LEN);
        assert_eq!(Handover::decode(&body).unwrap(), handover);
        // A newer holder appended a field: an older snapfs still attaches.
        body.extend_from_slice(&[0xaa; 12]);
        assert_eq!(Handover::decode(&body).unwrap(), handover);
        assert!(matches!(Handover::decode(&body[..40]), Err(FuseError::Malformed { .. })));
        body[0] = 2;
        assert!(matches!(Handover::decode(&body), Err(FuseError::Unsupported(_))));
        assert!(matches!(Handover::decode(&[]), Err(FuseError::Malformed { .. })));
    }

    #[test]
    fn ages_and_counters_round_trip() {
        let ages = vec![
            RequestAge { key: 5, age_ms: 0 },
            RequestAge { key: u64::MAX >> 1, age_ms: 9_999 },
        ];
        let body = encode_ages(&ages);
        assert_eq!(decode_ages(&body).unwrap(), ages);
        assert!(decode_ages(&body[..body.len() - 1]).is_err());
        assert!(decode_ages(&[9, 0, 0, 0]).is_err());

        let counters = Counters::new();
        counters.add(Counter::HolderParked, 3);
        let named = decode_counters(&encode_counters(&counters)).unwrap();
        assert_eq!(named.len(), Counter::ALL.len());
        assert!(named.contains(&("holder.parked".to_owned(), 3)));
        assert!(decode_counters(&[4, b'a']).is_err());
    }

    #[test]
    fn the_command_line_has_no_defaults() {
        let line = "--run-dir /run/hyperrepo --threads 12 --max-background 256 \
                    --congestion-threshold 192 --park-timeout-ms 10000 --node-table-reserve 1073741824";
        let words = |line: &str| line.split_whitespace().map(String::from).collect::<Vec<_>>();
        let args = HolderArgs::parse(words(line)).unwrap();
        assert_eq!(args.run_dir, PathBuf::from("/run/hyperrepo"));
        assert_eq!((args.threads, args.max_background, args.congestion_threshold), (12, 256, 192));
        assert_eq!(
            (args.park_timeout, args.node_table_reserve),
            (Duration::from_secs(10), 1 << 30)
        );
        for broken in [
            "",
            "--run-dir /run/hyperrepo",
            &line.replace("--threads 12", "--threads 0"),
            &line.replace("--threads 12", "--threads many"),
            &line.replace("--threads 12", "--threads 253"),
            &line.replace("/run/hyperrepo", "relative"),
            &format!("{line} --extra 1"),
            &format!("{line} --threads 4"),
            &format!("{line} --threads"),
        ] {
            assert!(HolderArgs::parse(words(broken)).is_err(), "{broken}");
        }
    }

    /// Read one request from a descriptor of the fake kernel into the
    /// holder and write what the holder decides.
    fn pump(
        core: &mut HolderCore,
        kernel: &Arc<FakeKernel>,
        descriptor: u16,
        now: Instant,
    ) -> HolderAction {
        let transport = kernel.descriptor(usize::from(descriptor));
        let mut buffer = vec![0u8; abi::MIN_READ_BUFFER];
        let len = transport.recv(&mut buffer).unwrap();
        let action = core.on_request(descriptor, &buffer[..len], now);
        match &action {
            HolderAction::Reply(reply) => transport.send(&[reply]).unwrap(),
            HolderAction::ReplyOn { descriptor, reply } => {
                kernel.descriptor(usize::from(*descriptor)).send(&[reply]).unwrap();
            }
            _ => {}
        }
        action
    }

    #[test]
    fn the_holder_answers_what_it_can_and_bounds_the_rest_on_the_right_descriptor() {
        let kernel = FakeKernel::new(2);
        let mut core = HolderCore::new(Duration::from_secs(10));
        let start = Instant::now();
        let statfs = kernel.request(Opcode::Statfs, 1, &[]);
        let ioctl = kernel.request(Opcode::Ioctl, 5, &[0; 32]);

        assert!(matches!(pump(&mut core, &kernel, 0, start), HolderAction::Reply(_)));
        assert!(matches!(pump(&mut core, &kernel, 1, start), HolderAction::Reply(_)));
        // A close must not wait for a snapfs: FLUSH gets what snapfs
        // answers, after which the kernel sends no more.
        let flush = kernel.request(Opcode::Other(abi::FLUSH), 5, &[0; 24]);
        assert!(matches!(pump(&mut core, &kernel, 1, start), HolderAction::Reply(_)));
        assert_eq!(kernel.reply(flush).unwrap().header.error, -Errno::ENOSYS.0);
        assert_eq!(core.counters().get(Counter::HolderAnswered), 3);
        // The requests behind it in the queue.
        let read = kernel.request(Opcode::Read, 5, &[0; 40]);
        let lookup = kernel.lookup(1, b"name");
        kernel.request(Opcode::Forget, 5, &[1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(pump(&mut core, &kernel, 1, start), HolderAction::Parked);
        assert_eq!(
            pump(&mut core, &kernel, 0, start + Duration::from_secs(4)),
            HolderAction::Parked
        );
        assert_eq!(pump(&mut core, &kernel, 0, start), HolderAction::Kept);
        assert_eq!(kernel.reply(statfs).unwrap().header.len, 96);
        assert_eq!(kernel.reply(ioctl).unwrap().header.error, -Errno::ENOTTY.0);
        assert_eq!((core.parked(), kernel.in_flight()), (2, 2));

        // Nothing is due before the bound; at the bound each request
        // fails on the descriptor it was read from, which the fake
        // kernel checks as the real one does.
        assert!(core.expire(start + Duration::from_secs(9)).is_empty());
        assert_eq!(core.next_expiry(), Some(start + Duration::from_secs(10)));
        let due = core.expire(start + Duration::from_secs(10));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].descriptor, 1);
        let wrong = kernel.descriptor(0).send(&[&due[0].reply]);
        assert!(matches!(wrong, Err(TransportError::NotInFlight)));
        kernel.descriptor(1).send(&[&due[0].reply]).unwrap();
        assert_eq!(kernel.reply(read).unwrap().header.error, -Errno::EIO.0);
        assert!(kernel.reply(lookup).is_none());
        assert_eq!(core.counters().get(Counter::HolderExpired), 1);
    }

    #[test]
    fn a_handover_passes_forgets_and_ages_and_no_request() {
        let kernel = FakeKernel::new(2);
        let mut core = HolderCore::new(Duration::from_secs(10));
        let start = Instant::now();
        let read = kernel.request(Opcode::Read, 5, &[0; 40]);
        kernel.request(Opcode::BatchForget, 0, &[0; 24]);
        pump(&mut core, &kernel, 0, start);
        pump(&mut core, &kernel, 0, start);

        let batch = core.begin_handover(start + Duration::from_secs(3));
        assert_eq!(batch.forgets.len(), 1);
        assert_eq!(batch.ages, [RequestAge { key: read, age_ms: 3_000 }]);
        assert_eq!(core.parked(), 0);
        // Nothing the holder parked can expire in the holder any more.
        assert!(core.expire(start + Duration::from_secs(60)).is_empty());

        // The next snapfs writes the resend notification on one of its
        // descriptors and reads the request again, on any of them.
        let snapfs = kernel.descriptor(1);
        snapfs.send(&[&abi::resend_notification()]).unwrap();
        assert_eq!((kernel.in_flight(), kernel.resends()), (0, 1));
        let mut buffer = vec![0u8; abi::MIN_READ_BUFFER];
        let len = snapfs.recv(&mut buffer).unwrap();
        let again = InHeader::parse(&buffer[..len]).unwrap();
        assert_eq!(again.unique, read | abi::UNIQUE_RESEND);
        snapfs.send(&[&OutHeader::error(again.unique, Errno::EIO).encode()]).unwrap();
        assert!(kernel.reply(read).is_some());

        // The snapfs dies with a READ parked that it told the holder of:
        // the holder keeps the READ's first time across the resend.
        let later = start + Duration::from_secs(20);
        let second = kernel.request(Opcode::Read, 6, &[0; 40]);
        snapfs.recv(&mut buffer).unwrap();
        core.on_ages(&[RequestAge { key: second, age_ms: 7_000 }], later);
        core.on_detach(later);
        kernel.descriptor(0).send(&[&abi::resend_notification()]).unwrap();
        assert_eq!(pump(&mut core, &kernel, 0, later), HolderAction::Parked);
        assert!(core.expire(later + Duration::from_secs(2)).is_empty());
        assert_eq!(core.expire(later + Duration::from_secs(3)).len(), 1);
    }

    #[test]
    fn ages_a_draining_snapfs_named_reach_a_snapfs_that_attaches_before_the_resend_is_read() {
        let kernel = FakeKernel::new(2);
        let mut core = HolderCore::new(Duration::from_secs(10));
        let start = Instant::now();
        // A snapfs serves and holds a READ for four seconds, then drains:
        // it names the READ and leaves.
        core.begin_handover(start);
        let read = kernel.request(Opcode::Read, 5, &[0; 40]);
        let mut buffer = vec![0u8; abi::MIN_READ_BUFFER];
        kernel.descriptor(1).recv(&mut buffer).unwrap();
        let drained = start + Duration::from_secs(4);
        core.on_ages(&[RequestAge { key: read, age_ms: 4_000 }], drained);
        core.on_detach(drained);
        // The next snapfs connects before the holder has read anything
        // back: nothing is parked, and the age still crosses.
        assert_eq!(core.parked(), 0);
        let batch = core.begin_handover(drained + Duration::from_secs(1));
        assert_eq!(batch.ages, [RequestAge { key: read, age_ms: 5_000 }]);
    }

    #[test]
    fn the_packets_of_a_handover_read_back_as_the_batch() {
        let hello = handover();
        let batch = HandoverBatch {
            forgets: vec![vec![1; 48], vec![2; 72]],
            ages: (0..MAX_AGES as u64 + 5).map(|key| RequestAge { key, age_ms: 7 }).collect(),
        };
        let packets = batch.packets(&hello);
        // Hello, two forgets, two Ages packets, the end.
        assert_eq!(packets.len(), 6);
        assert!(packets.iter().all(|packet| packet.len() <= MAX_PACKET_LEN));
        assert_eq!(packets[3].len(), MAX_PACKET_LEN);

        let mut reader = HandoverReader::new();
        let mut done = None;
        for packet in &packets {
            assert!(done.is_none());
            done = reader.on_packet(packet).unwrap();
            // A packet kind of a newer holder is skipped.
            assert_eq!(reader.on_packet(&99u32.to_le_bytes()).unwrap(), None);
        }
        assert_eq!(done, Some((hello, batch.clone())));

        // An empty handover is Hello and the end.
        let empty = HandoverBatch::default().packets(&hello);
        assert_eq!(empty.len(), 2);
        assert_eq!(
            split_packet(&empty[1]).unwrap(),
            (Some(PacketKind::HandoverEnd), &[0u8; 4][..])
        );

        // Refused: no Hello first, a lost Forget, a second Hello, a cut packet.
        assert!(HandoverReader::new().on_packet(&packets[1]).is_err());
        let mut lossy = HandoverReader::new();
        lossy.on_packet(&packets[0]).unwrap();
        lossy.on_packet(&packets[1]).unwrap();
        assert!(lossy.on_packet(&packets[5]).is_err());
        let mut twice = HandoverReader::new();
        twice.on_packet(&packets[0]).unwrap();
        assert!(twice.on_packet(&packets[0]).is_err());
        assert!(split_packet(&[1, 0]).is_err());
        assert_eq!(packet(PacketKind::Serving, &[]), [5, 0, 0, 0]);
    }

    #[test]
    fn a_failed_handover_gives_its_forgets_back_in_order() {
        let kernel = FakeKernel::new(1);
        let mut core = HolderCore::new(Duration::from_secs(10));
        let start = Instant::now();
        let read = kernel.request(Opcode::Read, 5, &[0; 40]);
        kernel.request(Opcode::Forget, 5, &[1; 8]);
        pump(&mut core, &kernel, 0, start);
        pump(&mut core, &kernel, 0, start);
        let batch = core.begin_handover(start + Duration::from_secs(1));
        assert_eq!((batch.forgets.len(), batch.ages.len(), core.parked()), (1, 1, 0));

        // The snapfs died before Serving. A FORGET that arrives after the
        // detach is kept behind the ones of the failed batch.
        core.restore_forgets(batch.forgets.clone());
        core.on_detach(start + Duration::from_secs(2));
        kernel.descriptor(0).send(&[&abi::resend_notification()]).unwrap();
        kernel.request(Opcode::Forget, 6, &[2; 8]);
        assert_eq!(
            pump(&mut core, &kernel, 0, start + Duration::from_secs(2)),
            HolderAction::Parked
        );
        assert_eq!(pump(&mut core, &kernel, 0, start + Duration::from_secs(2)), HolderAction::Kept);

        // The READ kept its first time across the failed handover, and
        // the next handover carries both forgets, oldest first.
        let next = core.begin_handover(start + Duration::from_secs(4));
        assert_eq!(next.ages, [RequestAge { key: read, age_ms: 4_000 }]);
        assert_eq!(next.forgets.len(), 2);
        assert_eq!(next.forgets[0], batch.forgets[0]);
        assert_eq!(&next.forgets[1][abi::IN_HEADER_LEN..], &[2; 8]);
    }

    #[test]
    fn an_interrupt_ends_a_parked_request_with_eintr() {
        let kernel = FakeKernel::new(1);
        let mut core = HolderCore::new(Duration::from_secs(10));
        let now = Instant::now();
        let read = kernel.request(Opcode::Read, 5, &[0; 40]);
        pump(&mut core, &kernel, 0, now);
        kernel.request(Opcode::Interrupt, 0, &read.to_le_bytes());
        assert!(matches!(pump(&mut core, &kernel, 0, now), HolderAction::ReplyOn { .. }));
        assert_eq!(kernel.reply(read).unwrap().header.error, -Errno::EINTR.0);
        assert_eq!(core.parked(), 0);
        // An interrupt of something that is not parked is dropped.
        kernel.request(Opcode::Interrupt, 0, &99u64.to_le_bytes());
        assert_eq!(pump(&mut core, &kernel, 0, now), HolderAction::Nothing);
    }
}
