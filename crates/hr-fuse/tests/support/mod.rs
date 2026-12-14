//! A minimal read-only file system over [`Transport`], for the tests that
//! need a real mount: a few fixed files, real wire bytes, a count of
//! every opcode, and two ways to hold a request back.
//!
//! ```text
//! /hello.txt        "hello, hyperrepo\n"
//! /link             -> hello.txt
//! /dir/a.txt        "a\n"
//! /dir/b.txt        "b\n"
//! /big.bin          300 KiB of a pattern
//! /parked.txt       a READ of it is never answered in park mode
//! /parked-name      a LOOKUP of it is never answered in park mode
//! /expire.txt
//! /eio.txt          every READ of it fails with EIO
//! /f<n>             4 KiB each, any n: for round-trip measurements
//! /gate-<x>         absent; the LOOKUP waits for a second one in flight
//! anything else     absent, as a negative entry that never expires
//! ```

#![allow(dead_code, reason = "each test binary uses its own part of the support code")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use hr_fuse::abi::{self, Errno, InHeader, Opcode, OutHeader};
use hr_fuse::transport::{ThreadBuffers, Transport, TransportError};

pub(crate) const HELLO: &[u8] = b"hello, hyperrepo\n";
pub(crate) const PARKED: &[u8] = b"read after a restart\n";
pub(crate) const EXPIRE: &[u8] = b"read after the bound\n";
pub(crate) const NAMED: &[u8] = b"looked up after a restart\n";

const ROOT: u64 = abi::ROOT_ID;
const HELLO_INO: u64 = 2;
const LINK_INO: u64 = 3;
const DIR_INO: u64 = 4;
const A_INO: u64 = 5;
const B_INO: u64 = 6;
const BIG_INO: u64 = 7;
const PARKED_INO: u64 = 8;
const EXPIRE_INO: u64 = 9;
const NAMED_INO: u64 = 10;
const EIO_INO: u64 = 11;
const SMALL_BASE: u64 = 1000;

const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;

/// How long a gated LOOKUP waits for a second one before it gives up.
pub(crate) const GATE_WAIT: Duration = Duration::from_millis(1500);

/// The content of `/big.bin`.
pub(crate) fn big() -> Vec<u8> {
    (0..300 * 1024u32).map(|at| at.to_le_bytes()[0] ^ at.to_le_bytes()[1]).collect()
}

/// The content of `/f<n>`.
pub(crate) fn small(n: u64) -> Vec<u8> {
    n.to_le_bytes().iter().copied().cycle().take(4096).collect()
}

/// Whether this process may mount: effective uid 0 and `/dev/fuse`.
pub(crate) fn privileged() -> bool {
    use std::os::unix::fs::MetadataExt;
    let root = std::fs::metadata("/proc/self").is_ok_and(|meta| meta.uid() == 0);
    root && Path::new("/dev/fuse").exists()
}

/// A scratch directory under `/tmp`, where the rig allows mount points
/// and where a socket path stays short.
pub(crate) fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/hr-p4a-fuse-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// What the file system does with a request it must not answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Answer everything.
    Serve,
    /// Never answer a READ of `/parked.txt` or a LOOKUP of `/parked-name`.
    Park,
}

/// What to do with one request.
#[derive(Debug)]
pub(crate) enum Action {
    /// Write this reply.
    Reply(Vec<u8>),
    /// The message has no reply.
    Nothing,
    /// Leave the request unanswered; the text says which it is.
    Park(&'static str),
}

/// The file system.
#[derive(Debug)]
pub(crate) struct TestFs {
    mode: Mode,
    counts: Mutex<BTreeMap<u32, u64>>,
    /// The largest `size` of a READ request seen.
    pub(crate) max_read: AtomicU32,
    gate: Mutex<u32>,
    gate_moved: Condvar,
    /// Gated LOOKUPs that waited the whole [`GATE_WAIT`] alone.
    pub(crate) gate_timeouts: AtomicU64,
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn ok(unique: u64, payload: &[u8]) -> Action {
    let mut reply = OutHeader::ok(unique, payload.len()).encode().to_vec();
    reply.extend_from_slice(payload);
    Action::Reply(reply)
}

fn error(unique: u64, errno: Errno) -> Action {
    Action::Reply(OutHeader::error(unique, errno).encode().to_vec())
}

/// A LOOKUP reply for a name that does not exist: node 0 with an entry
/// timeout, which the kernel keeps as a negative entry.
pub(crate) fn negative_entry(unique: u64) -> Vec<u8> {
    let mut payload = vec![0u8; abi::ENTRY_OUT_LEN];
    payload[16..24].copy_from_slice(&abi::TIMEOUT_FOREVER_SECS.to_le_bytes());
    let mut reply = OutHeader::ok(unique, payload.len()).encode().to_vec();
    reply.extend_from_slice(&payload);
    reply
}

/// The name of a LOOKUP request.
pub(crate) fn lookup_name(request: &[u8]) -> &[u8] {
    let name = &request[abi::IN_HEADER_LEN..];
    name.split(|byte| *byte == 0).next().unwrap_or_default()
}

impl TestFs {
    pub(crate) fn new(mode: Mode) -> TestFs {
        TestFs {
            mode,
            counts: Mutex::new(BTreeMap::new()),
            max_read: AtomicU32::new(0),
            gate: Mutex::new(0),
            gate_moved: Condvar::new(),
            gate_timeouts: AtomicU64::new(0),
        }
    }

    /// Requests of this opcode seen so far.
    pub(crate) fn count(&self, opcode: Opcode) -> u64 {
        self.counts.lock().unwrap().get(&opcode.as_u32()).copied().unwrap_or(0)
    }

    /// Every request seen so far that expects a reply.
    pub(crate) fn round_trips(&self) -> u64 {
        let counts = self.counts.lock().unwrap();
        counts
            .iter()
            .filter(|(raw, _)| Opcode::from_u32(**raw).expects_reply())
            .map(|(_, n)| n)
            .sum()
    }

    fn content(ino: u64) -> Option<Vec<u8>> {
        Some(match ino {
            HELLO_INO => HELLO.to_vec(),
            LINK_INO => b"hello.txt".to_vec(),
            A_INO => b"a\n".to_vec(),
            B_INO => b"b\n".to_vec(),
            BIG_INO => big(),
            PARKED_INO => PARKED.to_vec(),
            EXPIRE_INO => EXPIRE.to_vec(),
            NAMED_INO => NAMED.to_vec(),
            EIO_INO => b"never read\n".to_vec(),
            ino if ino >= SMALL_BASE => small(ino - SMALL_BASE),
            _ => return None,
        })
    }

    /// Mode and size of a node.
    fn stat(ino: u64) -> Option<(u32, u64)> {
        match ino {
            ROOT | DIR_INO => Some((S_IFDIR | 0o755, 0)),
            LINK_INO => Some((S_IFLNK | 0o777, 9)),
            BIG_INO => Some((S_IFREG | 0o644, 300 * 1024)),
            ino if ino >= SMALL_BASE => Some((S_IFREG | 0o644, 4096)),
            ino => Self::content(ino).map(|content| (S_IFREG | 0o644, content.len() as u64)),
        }
    }

    fn entries(dir: u64) -> &'static [(&'static str, u64)] {
        match dir {
            ROOT => &[
                ("hello.txt", HELLO_INO),
                ("link", LINK_INO),
                ("dir", DIR_INO),
                ("big.bin", BIG_INO),
                ("parked.txt", PARKED_INO),
                ("expire.txt", EXPIRE_INO),
                ("parked-name", NAMED_INO),
                ("eio.txt", EIO_INO),
            ],
            DIR_INO => &[("a.txt", A_INO), ("b.txt", B_INO)],
            _ => &[],
        }
    }

    /// `fuse_attr`.
    fn attr(ino: u64) -> [u8; abi::ATTR_LEN] {
        let (mode, size) = Self::stat(ino).unwrap_or((0, 0));
        let mut attr = [0u8; abi::ATTR_LEN];
        attr[0..8].copy_from_slice(&ino.to_le_bytes());
        attr[8..16].copy_from_slice(&size.to_le_bytes());
        attr[16..24].copy_from_slice(&size.div_ceil(512).to_le_bytes());
        for time in [24, 32, 40] {
            attr[time..time + 8].copy_from_slice(&1_000_000_000u64.to_le_bytes());
        }
        attr[60..64].copy_from_slice(&mode.to_le_bytes());
        let nlink: u32 = if mode & S_IFDIR != 0 { 2 } else { 1 };
        attr[64..68].copy_from_slice(&nlink.to_le_bytes());
        attr[80..84].copy_from_slice(&4096u32.to_le_bytes());
        attr
    }

    /// `fuse_entry_out` with timeouts that never expire.
    fn entry(ino: u64) -> [u8; abi::ENTRY_OUT_LEN] {
        let mut entry = [0u8; abi::ENTRY_OUT_LEN];
        entry[0..8].copy_from_slice(&ino.to_le_bytes());
        entry[16..24].copy_from_slice(&abi::TIMEOUT_FOREVER_SECS.to_le_bytes());
        entry[24..32].copy_from_slice(&abi::TIMEOUT_FOREVER_SECS.to_le_bytes());
        entry[40..].copy_from_slice(&Self::attr(ino));
        entry
    }

    fn lookup(&self, unique: u64, parent: u64, name: &[u8]) -> Action {
        if parent == ROOT && name == b"parked-name" && self.mode == Mode::Park {
            return Action::Park("LOOKUP");
        }
        if parent == ROOT && name.starts_with(b"gate-") {
            let mut waiting = self.gate.lock().unwrap();
            *waiting += 1;
            self.gate_moved.notify_all();
            let (_waiting, timeout) =
                self.gate_moved.wait_timeout_while(waiting, GATE_WAIT, |seen| *seen < 2).unwrap();
            if timeout.timed_out() {
                self.gate_timeouts.fetch_add(1, Ordering::Relaxed);
            }
            return Action::Reply(negative_entry(unique));
        }
        let name = std::str::from_utf8(name).unwrap_or_default();
        let found =
            Self::entries(parent).iter().find(|(entry, _)| *entry == name).map(|(_, ino)| *ino);
        let small =
            name.strip_prefix('f').and_then(|n| n.parse::<u64>().ok()).filter(|_| parent == ROOT);
        match found.or(small.map(|n| SMALL_BASE + n)) {
            Some(ino) => ok(unique, &Self::entry(ino)),
            None => Action::Reply(negative_entry(unique)),
        }
    }

    /// READDIR and READDIRPLUS: the entries from `offset` on that fit
    /// `size`. An entry's offset is its position plus one.
    fn readdir(unique: u64, dir: u64, body: &[u8], plus: bool) -> Action {
        let offset = usize::try_from(u64_at(body, 8)).unwrap();
        let size = u32_at(body, 16) as usize;
        let mut payload = Vec::new();
        for (index, (name, ino)) in Self::entries(dir).iter().enumerate().skip(offset) {
            let mut entry = Vec::new();
            if plus {
                entry.extend_from_slice(&Self::entry(*ino));
            }
            let (mode, _) = Self::stat(*ino).unwrap_or((0, 0));
            entry.extend_from_slice(&ino.to_le_bytes());
            entry.extend_from_slice(&(index as u64 + 1).to_le_bytes());
            entry.extend_from_slice(&u32::try_from(name.len()).unwrap().to_le_bytes());
            entry.extend_from_slice(&(mode >> 12).to_le_bytes());
            entry.extend_from_slice(name.as_bytes());
            entry.resize(entry.len().next_multiple_of(8), 0);
            if payload.len() + entry.len() > size {
                break;
            }
            payload.extend_from_slice(&entry);
        }
        ok(unique, &payload)
    }

    /// Decide what to do with one request.
    pub(crate) fn handle(&self, request: &[u8]) -> Action {
        let Some(header) = InHeader::parse(request) else { return Action::Nothing };
        *self.counts.lock().unwrap().entry(header.opcode.as_u32()).or_default() += 1;
        let body = &request[abi::IN_HEADER_LEN..];
        let (unique, ino) = (header.unique, header.nodeid);
        match header.opcode {
            Opcode::Lookup => self.lookup(unique, ino, lookup_name(request)),
            Opcode::Forget | Opcode::BatchForget | Opcode::Interrupt => Action::Nothing,
            Opcode::Getattr => {
                if Self::stat(ino).is_none() {
                    return error(unique, Errno::ESTALE);
                }
                let mut payload = vec![0u8; abi::ATTR_OUT_LEN];
                payload[0..8].copy_from_slice(&abi::TIMEOUT_FOREVER_SECS.to_le_bytes());
                payload[16..].copy_from_slice(&Self::attr(ino));
                ok(unique, &payload)
            }
            Opcode::Readlink if ino == LINK_INO => ok(unique, b"hello.txt"),
            Opcode::Read => {
                if ino == PARKED_INO && self.mode == Mode::Park {
                    return Action::Park("READ");
                }
                if ino == EIO_INO {
                    return error(unique, Errno::EIO);
                }
                let Some(content) = Self::content(ino) else { return error(unique, Errno::ESTALE) };
                let offset = usize::try_from(u64_at(body, 8)).unwrap().min(content.len());
                let size = u32_at(body, 16);
                self.max_read.fetch_max(size, Ordering::Relaxed);
                let end = (offset + size as usize).min(content.len());
                ok(unique, &content[offset..end])
            }
            Opcode::Statfs => Action::Reply(abi::statfs_reply(unique).to_vec()),
            Opcode::Getxattr | Opcode::Listxattr => error(unique, Errno::ENODATA),
            Opcode::Readdir => Self::readdir(unique, ino, body, false),
            Opcode::Readdirplus => Self::readdir(unique, ino, body, true),
            Opcode::Ioctl => error(unique, Errno::ENOTTY),
            // OPEN and OPENDIR among them: the kernel then stops sending both.
            _ => error(unique, Errno::ENOSYS),
        }
    }
}

/// Serve requests of one descriptor until the session is gone. `log`
/// gets one line for every request that arrived a second time after a
/// resend, for every request left parked, and for every failure. A
/// thread that parks a request stops reading: the next request is then
/// read by another thread, on another descriptor.
pub(crate) fn serve(
    fs: &TestFs,
    transport: &dyn Transport,
    descriptor: usize,
    log: &dyn Fn(String),
) {
    let mut buffers = ThreadBuffers::new();
    loop {
        let len = match transport.recv(&mut buffers.request) {
            Ok(len) => len,
            Err(TransportError::SessionGone) => return,
            Err(error) => {
                log(format!("FAILED recv descriptor={descriptor}: {error}"));
                return;
            }
        };
        let request = &buffers.request[..len];
        let Some(header) = InHeader::parse(request) else {
            log(format!("FAILED parse descriptor={descriptor} len={len}"));
            continue;
        };
        let opcode = header.opcode.as_u32();
        if header.unique & abi::UNIQUE_RESEND != 0 {
            log(format!(
                "RESENT opcode={opcode} unique={:#x} descriptor={descriptor}",
                header.unique
            ));
        }
        match fs.handle(request) {
            Action::Reply(reply) => match transport.send(&[&reply]) {
                Ok(()) => {}
                Err(TransportError::SessionGone) => return,
                Err(error) => log(format!(
                    "FAILED reply opcode={opcode} unique={:#x} descriptor={descriptor}: {error}",
                    header.unique
                )),
            },
            Action::Nothing => {}
            Action::Park(what) => {
                log(format!("PARKED {what} unique={:#x} descriptor={descriptor}", header.unique));
                loop {
                    std::thread::park();
                }
            }
        }
    }
}
