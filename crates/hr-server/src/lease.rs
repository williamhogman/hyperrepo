//! Leases.
//!
//! A node holds a lease on every record base and pinned commit. The
//! server never drops a leased commit, its trees, blobs or history, so a
//! worktree on a branch deleted upstream stays readable and attachable on
//! another node (architecture, sections 8.4 and 9.2).
//!
//! ## File: `<state>/leases`
//!
//! A record log (`crate::log`, the shape of the ref log and of the
//! commit table): the `hr_common::durable` header (magic `HRLEASE\0`,
//! version 2), then one record per grant, appended and synced; the
//! latest record for a (node, commit) pair wins. The body of a record:
//!
//! ```text
//! 0   commit        20 bytes
//! 20  kept_until    u64le   seconds since the Unix epoch
//! 28  node          the rest: the node's name, UTF-8, 1 to 1,024 bytes
//! ```
//!
//! The file is rewritten without dead records (superseded or expired)
//! when they outnumber the live ones. What a crash leaves behind the
//! last whole record is dropped at open, by the one rule of the record
//! log: a part of a record, or zeros of any length (a grant of several
//! commits is one write of several records). Its grant was never
//! answered. A damaged record with a whole one behind it is refused: an
//! acknowledged lease is never read around.
//!
//! Version 1 of the file had records of a form of its own (96 bytes,
//! the node's name cut to 56). This build refuses such a file by its
//! version; no server was deployed with it.
//!
//! ## What a lease keeps
//!
//! A leased commit is pinned in the mirror under a lease ref for as
//! long as any lease on it runs ([`Leases::grant`], [`Leases::sweep`]),
//! so its history stays fetchable. Nothing is ever dropped from the
//! server store, leased or not: hr-store has no operation that drops
//! what a kept set does not reach (design document, section 15.2,
//! conflict 9), so no collection exists that a lease would have to hold
//! back (Q-STORE-1).
//!
//! ## Locks
//!
//! Two. The operation lock orders grants and sweeps and is held over
//! their git subprocesses; nothing else takes it. The table lock guards
//! the map and the file. It is held over the append of a grant and its
//! sync and over a rewrite of the file, and never over a subprocess.
//!
//! ## A write that fails
//!
//! A grant is in memory only after its records are in the file and
//! synced. A write or a sync that fails is cut off the file again
//! (`RecordLog::append_all`), so that no later record lands behind a
//! torn one, and the call fails: the node was not answered and asks
//! again.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use hr_common::durable::{DurableError, FileKind};
use hr_core::Oid;

use crate::ServerError;
use crate::log::RecordLog;
use crate::mirror::Mirror;

/// The file kind of the lease table.
pub const LEASE_FILE: FileKind = FileKind { magic: *b"HRLEASE\0", name: "lease table", version: 2 };

/// The longest lease the server grants: 7 days (architecture, section
/// 9.4). A longer request is granted this.
pub const MAX_LEASE: Duration = Duration::from_secs(7 * 24 * 3600);

/// The longest node name a lease is granted to, in bytes. A longer one
/// is refused, never cut: two nodes must not become one. Proposed, an
/// agent default: a host name has at most 253 bytes.
pub const MAX_NODE_BYTES: usize = 1024;

/// Bytes of a record's body before the node's name: the commit and the
/// instant.
const FIXED: usize = 20 + 8;

type Key = (String, Oid);

/// The body of the record of one grant.
fn encode(key: &Key, kept_until: u64) -> Vec<u8> {
    let mut body = Vec::with_capacity(FIXED + key.0.len());
    body.extend_from_slice(key.1.as_bytes());
    body.extend_from_slice(&kept_until.to_le_bytes());
    body.extend_from_slice(key.0.as_bytes());
    body
}

/// The grant a record's body holds, or `None` for a body that is not
/// one: it passed the log's checksum, so it was written that way.
fn decode(body: &[u8]) -> Option<(Key, u64)> {
    let (fixed, node) = body.split_at_checked(FIXED)?;
    let commit = Oid::from_slice(&fixed[..20]).ok()?;
    let kept_until = u64::from_le_bytes(fixed[20..].try_into().ok()?);
    if node.is_empty() || node.len() > MAX_NODE_BYTES {
        return None;
    }
    let node = std::str::from_utf8(node).ok()?;
    Some(((node.to_owned(), commit), kept_until))
}

#[derive(Debug)]
struct Table {
    log: RecordLog,
    /// The latest grant of every (node, commit) pair that a sweep has
    /// not found expired.
    live: HashMap<Key, u64>,
    /// Commits known to carry a lease ref in the mirror.
    pinned: HashSet<Oid>,
}

/// The lease table. One per server.
#[derive(Debug)]
pub struct Leases {
    mirror: Mirror,
    operation: Mutex<()>,
    table: Mutex<Table>,
}

impl Leases {
    /// Open or create the table at `path`, pinning leased commits in
    /// `mirror`. A torn tail is dropped.
    pub fn open(path: &Path, mirror: &Mirror) -> Result<Leases, ServerError> {
        let (log, bodies) = RecordLog::open(path, LEASE_FILE)?;
        let mut live = HashMap::new();
        for body in &bodies {
            let (key, kept_until) = decode(body).ok_or(DurableError::Damaged {
                kind: LEASE_FILE.name,
                what: "a record that is not a lease",
            })?;
            live.insert(key, kept_until);
        }
        Ok(Leases {
            mirror: mirror.clone(),
            operation: Mutex::new(()),
            table: Mutex::new(Table { log, live, pinned: HashSet::new() }),
        })
    }

    /// Grant or renew the leases of one node. Returns, per commit and in
    /// order, the instant it is kept until, or `None` for a commit the
    /// server does not have. Durable before it returns, and the commit's
    /// lease ref is set in the mirror (`Mirror::set_lease_refs`). A node
    /// name that is empty or longer than [`MAX_NODE_BYTES`] is refused.
    pub fn grant(
        &self,
        node: &str,
        commits: &[Oid],
        duration: Duration,
        now_unix_secs: u64,
    ) -> Result<Vec<Option<u64>>, ServerError> {
        if node.is_empty() || node.len() > MAX_NODE_BYTES {
            return Err(ServerError::Invalid {
                field: "node",
                reason: format!(
                    "a node name has 1 to {MAX_NODE_BYTES} bytes; this one has {}",
                    node.len()
                ),
            });
        }
        let kept_until = now_unix_secs.saturating_add(duration.min(MAX_LEASE).as_secs()).max(1);
        let _operation = self.operation.lock().unwrap_or_else(PoisonError::into_inner);

        // The commits that carry no lease ref yet: is each in the mirror?
        let mut unpinned: Vec<Oid> = {
            let table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
            commits.iter().filter(|commit| !table.pinned.contains(*commit)).copied().collect()
        };
        unpinned.sort_unstable();
        unpinned.dedup();
        let present = self.mirror.commits_present(&unpinned)?;
        let new: Vec<Oid> = unpinned
            .iter()
            .zip(present)
            .filter_map(|(commit, has)| has.then_some(*commit))
            .collect();
        // The ref first: a crash between the two leaves a ref without a
        // lease, which the next sweep removes. The other order would
        // leave an acknowledged lease without its anchor.
        let pins: Vec<(Oid, bool)> = new.iter().map(|commit| (*commit, true)).collect();
        self.mirror.set_lease_refs(&pins)?;

        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        table.pinned.extend(new);
        let mut granted = Vec::with_capacity(commits.len());
        let mut appended: Vec<Vec<u8>> = Vec::new();
        let mut changed: HashSet<Key> = HashSet::new();
        for commit in commits {
            if !table.pinned.contains(commit) {
                granted.push(None);
                continue;
            }
            granted.push(Some(kept_until));
            let key = (node.to_owned(), *commit);
            // A commit named twice in one call is one record.
            if table.live.get(&key) != Some(&kept_until) && !changed.contains(&key) {
                appended.push(encode(&key, kept_until));
                changed.insert(key);
            }
        }
        if !appended.is_empty() {
            // One write and one sync for the whole call. The table in
            // memory follows the file, never the other way round: a
            // write that fails is cut off again and nothing is granted.
            let bodies: Vec<&[u8]> = appended.iter().map(Vec::as_slice).collect();
            table.log.append_all(&bodies, true)?;
            for key in changed {
                table.live.insert(key, kept_until);
            }
        }
        Leases::compact(&mut table)?;
        Ok(granted)
    }

    /// Forget the leases that ran out and bring the mirror's lease refs
    /// in step with the table: a ref for every leased commit, none for
    /// any other. Returns how many lease refs were removed. The server
    /// calls it at start and from its upkeep loop.
    pub fn sweep(&self, now_unix_secs: u64) -> Result<usize, ServerError> {
        let _operation = self.operation.lock().unwrap_or_else(PoisonError::into_inner);
        let leased: HashSet<Oid> = {
            let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
            table.live.retain(|_, kept_until| *kept_until > now_unix_secs);
            table.live.keys().map(|(_, commit)| *commit).collect()
        };
        let pinned: HashSet<Oid> = self.mirror.lease_refs()?.into_iter().collect();
        let mut unpinned: Vec<Oid> = leased.difference(&pinned).copied().collect();
        unpinned.sort_unstable();
        // A lease on a commit the mirror lost cannot be pinned. That is
        // left to fail at the node, loudly, not to fail the sweep.
        let present = self.mirror.commits_present(&unpinned)?;
        let mut changes: Vec<(Oid, bool)> = unpinned
            .iter()
            .zip(present)
            .filter_map(|(commit, has)| has.then_some((*commit, true)))
            .collect();
        let removed: Vec<Oid> = pinned.difference(&leased).copied().collect();
        changes.extend(removed.iter().map(|commit| (*commit, false)));
        self.mirror.set_lease_refs(&changes)?;
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        table.pinned =
            changes.iter().filter(|(_, keep)| *keep).map(|(commit, _)| *commit).collect();
        table.pinned.extend(pinned.intersection(&leased));
        Leases::compact(&mut table)?;
        Ok(removed.len())
    }

    /// Rewrite the file without dead records when they outnumber the
    /// live ones.
    fn compact(table: &mut Table) -> Result<(), ServerError> {
        let live = table.live.len() as u64;
        if table.log.records() <= live.saturating_mul(2).saturating_add(16) {
            return Ok(());
        }
        let mut keys: Vec<(&Key, &u64)> = table.live.iter().collect();
        keys.sort_unstable();
        let bodies: Vec<Vec<u8>> =
            keys.into_iter().map(|(key, kept_until)| encode(key, *kept_until)).collect();
        table.log.rewrite(&bodies)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node's name is kept whole: two names that share their first
    /// bytes, or differ in a byte a fixed field could not hold, stay
    /// two nodes. (Version 1 cut a name to 56 bytes and a checksum.)
    #[test]
    fn a_record_holds_the_whole_name_and_reads_back() {
        let commit = Oid::from_bytes([7; 20]);
        let long_a = format!("{}a", "n".repeat(MAX_NODE_BYTES - 1));
        let long_b = format!("{}b", "n".repeat(MAX_NODE_BYTES - 1));
        for node in ["node-a", "a\0b", "ab", "n\u{f6}d", long_a.as_str(), long_b.as_str()] {
            let key = (node.to_owned(), commit);
            let body = encode(&key, 1_700_000_000);
            assert_eq!(body.len(), FIXED + node.len());
            assert_eq!(decode(&body), Some((key, 1_700_000_000)));
        }
        // What is not a grant: no name, a name over the bound, a name
        // that is not UTF-8, a body cut inside its fixed part.
        let body = encode(&("node-a".to_owned(), commit), 9);
        assert_eq!(decode(&body[..FIXED]), None);
        assert_eq!(decode(&body[..FIXED - 1]), None);
        assert_eq!(decode(&[]), None);
        let mut not_utf8 = body.clone();
        not_utf8[FIXED] = 0xff;
        assert_eq!(decode(&not_utf8), None);
        let over = encode(&("n".repeat(MAX_NODE_BYTES + 1), commit), 9);
        assert_eq!(decode(&over), None);
    }

    #[cfg(target_os = "linux")]
    fn fixture(dir: &hr_testkit::TempDir) -> (Mirror, Oid) {
        use hr_testkit::{FixtureConfig, generate_fixture};
        let upstream = dir.path().join("upstream");
        generate_fixture(&upstream, &FixtureConfig { seed: 9, files: 6, commits: 2 }).unwrap();
        let mirror = Mirror::new(&dir.path().join("mirror.git"), &upstream.to_string_lossy());
        mirror.fetch().unwrap();
        let commit = mirror.refs().unwrap()[0].1;
        (mirror, commit)
    }

    /// A grant whose records cannot be written is not granted: the
    /// table in memory follows the file, and the next grant lands
    /// behind the last whole record.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_grant_that_cannot_be_written_is_not_granted() {
        let dir = hr_testkit::TempDir::new("hr-server-lease").unwrap();
        let (mirror, commit) = fixture(&dir);
        let path = dir.path().join("leases");
        let leases = Leases::open(&path, &mirror).unwrap();
        let hour = Duration::from_secs(3600);
        assert_eq!(leases.grant("node-a", &[commit], hour, 1_000).unwrap(), [Some(4_600)]);
        let size = std::fs::metadata(&path).unwrap().len();

        // The table's file, replaced by a device that takes no byte.
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        let real = leases.table.lock().unwrap().log.swap_file(full);
        assert!(leases.grant("node-b", &[commit], hour, 1_000).is_err());
        assert!(leases.grant("node-a", &[commit], hour, 2_000).is_err(), "a renewal");
        {
            let table = leases.table.lock().unwrap();
            let kept: Vec<u64> = table.live.values().copied().collect();
            assert_eq!(kept, [4_600], "a grant that was not written is in memory");
            assert_eq!(table.log.records(), 1);
        }
        leases.table.lock().unwrap().log.swap_file(real);
        // The file is as it was, and the next grant is read back.
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        assert_eq!(leases.grant("node-b", &[commit], hour, 1_000).unwrap(), [Some(4_600)]);
        drop(leases);
        let leases = Leases::open(&path, &mirror).unwrap();
        assert_eq!(leases.table.lock().unwrap().live.len(), 2);
    }

    /// A node name without a byte, or over the bound, is refused before
    /// anything is written; a file of version 1 is refused by its
    /// version, and a record that is not a lease is damage.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_out_of_bounds_and_a_file_of_another_form_are_refused() {
        use hr_common::error::{Classify, ErrorKind};
        let dir = hr_testkit::TempDir::new("hr-server-lease").unwrap();
        let (mirror, commit) = fixture(&dir);
        let path = dir.path().join("leases");
        let leases = Leases::open(&path, &mirror).unwrap();
        let hour = Duration::from_secs(3600);
        let size = std::fs::metadata(&path).unwrap().len();
        for node in [String::new(), "n".repeat(MAX_NODE_BYTES + 1)] {
            let error = leases.grant(&node, &[commit], hour, 1_000).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Invalid, "{error}");
        }
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        assert!(mirror.lease_refs().unwrap().is_empty());
        let longest = "n".repeat(MAX_NODE_BYTES);
        assert_eq!(leases.grant(&longest, &[commit], hour, 1_000).unwrap(), [Some(4_600)]);
        drop(leases);

        // The file of an earlier build: the same magic, version 1.
        let old = dir.path().join("leases-v1");
        let v1 = FileKind { version: 1, ..LEASE_FILE };
        std::fs::write(&old, crate::log::header(&v1)).unwrap();
        let error = Leases::open(&old, &mirror).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");

        // A whole record of the log whose body is no lease.
        let odd = dir.path().join("leases-odd");
        let (mut log, _) = RecordLog::open(&odd, LEASE_FILE).unwrap();
        log.append(b"not a lease", true).unwrap();
        drop(log);
        let error = Leases::open(&odd, &mirror).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Corrupt, "{error}");
    }
}
