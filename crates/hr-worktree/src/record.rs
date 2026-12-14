//! The worktree record: `wt/<id>/record` on the volume.
//!
//! The record is what attach rebuilds a worktree from, and the only
//! durable statement of which commit, view, tier and slot a worktree has
//! and of what is being done to it (R-ENG-STATE-IS-REBUILDABLE;
//! architecture, section 4.1).
//!
//! ## File format (version 1, little-endian)
//!
//! ```text
//! 0    header            32 bytes: hr_common::durable, magic "HRWTREC\0",
//!                        header length 32
//! 32   id                16 bytes
//! 48   state             u8     hr_common::WorktreeState
//! 49   tier              u8     hr_common::Tier
//! 50   slot              u16    0xffff: holds no slot
//! 52   view.contract     u32
//! 56   view.uid          u32
//! 60   view.gid          u32
//! 64   base              20 bytes   commit of the snapshot below
//! 84   root_tree         20 bytes   its root tree
//! 104  creation_epoch    u64    epoch of the seen set at creation
//! 112  creation_stamp    u64    raw stamp of the cookie at creation
//! 120  created_unix_ms   u64
//! 128  guard_stamp       u64    raw stamp of the removal guard; 0: none
//! 136  attach_stamp      u64    raw stamp of the cookie when the overlay
//!                               was last mounted; 0: never
//! 144  flags             u32    bit 0: forced removal; bit 1: deleting
//! 148  name_len          u16
//! 150  link_len          u16
//! 152  name              name_len bytes
//!      link              link_len bytes: the caller's symlink path
//!      checksum          u64    checksum64 of bytes 32 up to here
//! ```
//!
//! ## States
//!
//! | State | Means | Attach | Written by |
//! | --- | --- | --- | --- |
//! | `creating` | create is between its second and last step | decides by what the upper holds | create step 2 |
//! | `live` | mounted at its slot, or mountable there | mounts it | create step 6, attach |
//! | `parked` | unmounted and kept; holds no slot | only by id | the reaper |
//! | `removing` | a removal was accepted; the reap is not finished | never mounts; agent start resumes the reap | remove, before the hold is taken |
//! | `condemned` | forcibly removed while busy | never mounts; deleted after the next boot | forced remove |
//!
//! A `removing` record with the `deleting` flag has passed the late-work
//! check and lost its hold mount: its upper may be half deleted, and the
//! only way on is to finish deleting.
//!
//! ## Crash rules
//!
//! - The file is published by rename and is never changed in place.
//! - No request path syncs it: not creation, not removal. After a power
//!   loss it may be absent, empty, short, or one state behind. Each of
//!   those is safe:
//!   - absent, empty or short, or `creating`: attach decides by what the
//!     upper holds, never by the record alone (section 7.2);
//!   - `live` where `removing` or `condemned` was written: the removal
//!     did not happen. The worktree is back, with its upper whole,
//!     because nothing is deleted before the next rule.
//! - **The sync that precedes a deletion.** Before the first byte of user
//!   data is deleted, the record that says so is on disk: the reaper
//!   writes `removing` with the `deleting` flag and syncs file and
//!   directory; the deletion of a condemned worktree happens after a
//!   reboot, which is its own proof. The record itself is deleted last.
//! - The directory `wt/<id>/` exists before the record; a directory
//!   without a readable record is listed by `hr doctor` and never
//!   deleted while its upper holds more than creation wrote.

use std::path::PathBuf;

use hr_common::durable::{DurableError, FileKind, HEADER_LEN, checksum64};
use hr_common::{Epoch, Slot, SnapshotId, Stamp, Tier, View, WorktreeId, WorktreeState};
use hr_core::Oid;

/// The file kind of a worktree record.
pub const RECORD_FILE: FileKind =
    FileKind { magic: *b"HRWTREC\0", name: "worktree record", version: 1 };

const FIXED_LEN: usize = 152;
const FLAG_FORCED: u32 = 1;
const FLAG_DELETING: u32 = 1 << 1;
const NO_SLOT: u16 = 0xffff;

/// Longest worktree name, in bytes.
pub const MAX_NAME_LEN: usize = 64;

/// One worktree, as recorded on the volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The permanent id.
    pub id: WorktreeId,
    /// The name: `[A-Za-z0-9._-]`, 1 to 64 bytes; the id's text when the
    /// caller gave none.
    pub name: String,
    /// The state.
    pub state: WorktreeState,
    /// The tier it was made in.
    pub tier: Tier,
    /// The slot it is mounted at, or will be by attach. `None` while
    /// parked or condemned. A `removing` record keeps the slot it had:
    /// the slot is free for others as soon as the overlay left it, and
    /// `Lifecycle::load` gives a slot named twice to the record that is
    /// not `removing`.
    pub slot: Option<Slot>,
    /// The view of the snapshot below it.
    pub view: View,
    /// The commit of the snapshot below it. The lower never changes
    /// under a live mount, whatever HEAD says.
    pub base: Oid,
    /// The root tree of `base`.
    pub root_tree: Oid,
    /// The epoch of the seen set when the worktree was created: what the
    /// creation token's epoch stands for.
    pub creation_epoch: Epoch,
    /// The stamp of the cookie touched at the end of creation: what the
    /// creation token's stamp stands for.
    pub creation_stamp: Stamp,
    /// Creation time, milliseconds since the Unix epoch.
    pub created_unix_ms: u64,
    /// The stamp of the cookie touched by the removal guard, when a
    /// guarded removal is under way. The reaper's late-work check starts
    /// from it.
    pub guard_stamp: Option<Stamp>,
    /// The stamp of the cookie when the overlay was last mounted: by
    /// create or by attach. Origin attributes are stripped only from
    /// what changed since (`Mounter::strip_origin`).
    pub attach_stamp: Option<Stamp>,
    /// The removal under way was forced: no guard ran, and the reaper
    /// deletes without a late-work check.
    pub forced: bool,
    /// The reaper passed the late-work check, released the hold and is
    /// deleting. Only with state `removing`.
    pub deleting: bool,
    /// The symlink the caller asked for, if any.
    pub link: Option<PathBuf>,
}

impl Record {
    /// The snapshot below this worktree.
    #[must_use]
    pub fn snapshot(&self) -> SnapshotId {
        SnapshotId { view: self.view, commit: self.base }
    }

    /// Whether `name` is a valid worktree name.
    #[must_use]
    pub fn valid_name(name: &str) -> bool {
        (1..=MAX_NAME_LEN).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            && name != "."
            && name != ".."
    }

    /// The file's bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        use std::os::unix::ffi::OsStrExt;
        let link = self.link.as_ref().map(|link| link.as_os_str().as_bytes()).unwrap_or_default();
        let name = &self.name.as_bytes()[..self.name.len().min(usize::from(u16::MAX))];
        let link = &link[..link.len().min(usize::from(u16::MAX))];
        let mut out = Vec::with_capacity(FIXED_LEN + name.len() + link.len() + 8);
        // The header length is the constant 32.
        out.extend_from_slice(&RECORD_FILE.header(32));
        out.extend_from_slice(self.id.as_bytes());
        out.push(self.state as u8);
        out.push(self.tier as u8);
        out.extend_from_slice(&self.slot.map_or(NO_SLOT, Slot::number).to_le_bytes());
        out.extend_from_slice(&self.view.contract.to_le_bytes());
        out.extend_from_slice(&self.view.uid.to_le_bytes());
        out.extend_from_slice(&self.view.gid.to_le_bytes());
        out.extend_from_slice(self.base.as_bytes());
        out.extend_from_slice(self.root_tree.as_bytes());
        out.extend_from_slice(&self.creation_epoch.0.to_le_bytes());
        out.extend_from_slice(&self.creation_stamp.raw().to_le_bytes());
        out.extend_from_slice(&self.created_unix_ms.to_le_bytes());
        out.extend_from_slice(&self.guard_stamp.map_or(0, Stamp::raw).to_le_bytes());
        out.extend_from_slice(&self.attach_stamp.map_or(0, Stamp::raw).to_le_bytes());
        let flags = if self.forced { FLAG_FORCED } else { 0 }
            | if self.deleting { FLAG_DELETING } else { 0 };
        out.extend_from_slice(&flags.to_le_bytes());
        // Both lengths were cut to fit above.
        out.extend_from_slice(&u16::try_from(name.len()).unwrap_or(u16::MAX).to_le_bytes());
        out.extend_from_slice(&u16::try_from(link.len()).unwrap_or(u16::MAX).to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(link);
        let sum = checksum64(&out[HEADER_LEN..]);
        out.extend_from_slice(&sum.to_le_bytes());
        out
    }

    /// Parse a record file. Every defect is an error; nothing is guessed.
    pub fn decode(bytes: &[u8]) -> Result<Record, DurableError> {
        use std::os::unix::ffi::OsStrExt;
        let damaged = |what: &'static str| DurableError::Damaged { kind: RECORD_FILE.name, what };
        RECORD_FILE.check(bytes)?;
        if bytes.len() < FIXED_LEN + 8 {
            return Err(damaged("shorter than a record"));
        }
        let (body, sum) = bytes.split_at(bytes.len() - 8);
        let mut stored = [0u8; 8];
        stored.copy_from_slice(sum);
        if u64::from_le_bytes(stored) != checksum64(&body[HEADER_LEN..]) {
            return Err(damaged("checksum"));
        }
        let u16_at = |at: usize| u16::from_le_bytes([body[at], body[at + 1]]);
        let u32_at = |at: usize| u32::from(u16_at(at)) | (u32::from(u16_at(at + 2)) << 16);
        let u64_at = |at: usize| u64::from(u32_at(at)) | (u64::from(u32_at(at + 4)) << 32);
        let oid_at = |at: usize| {
            let mut raw = [0u8; 20];
            raw.copy_from_slice(&body[at..at + 20]);
            Oid::from_bytes(raw)
        };
        let mut id = [0u8; 16];
        id.copy_from_slice(&body[32..48]);
        let (name_len, link_len) = (usize::from(u16_at(148)), usize::from(u16_at(150)));
        let flags = u32_at(144);
        if flags & !(FLAG_FORCED | FLAG_DELETING) != 0 {
            return Err(damaged("unknown flag"));
        }
        if body.len() != FIXED_LEN + name_len + link_len {
            return Err(damaged("lengths do not add up"));
        }
        let name = std::str::from_utf8(&body[FIXED_LEN..FIXED_LEN + name_len])
            .map_err(|_| damaged("name is not UTF-8"))?;
        let link = &body[FIXED_LEN + name_len..];
        let slot = match u16_at(50) {
            NO_SLOT => None,
            number => Some(Slot::new(number).ok_or_else(|| damaged("slot out of range"))?),
        };
        Ok(Record {
            id: WorktreeId::from_bytes(id),
            name: name.to_owned(),
            state: WorktreeState::from_u8(body[48]).ok_or_else(|| damaged("unknown state"))?,
            tier: Tier::from_u8(body[49]).ok_or_else(|| damaged("unknown tier"))?,
            slot,
            view: View { contract: u32_at(52), uid: u32_at(56), gid: u32_at(60) },
            base: oid_at(64),
            root_tree: oid_at(84),
            creation_epoch: Epoch(u64_at(104)),
            creation_stamp: Stamp::from_raw(u64_at(112)),
            created_unix_ms: u64_at(120),
            guard_stamp: Some(u64_at(128)).filter(|raw| *raw != 0).map(Stamp::from_raw),
            attach_stamp: Some(u64_at(136)).filter(|raw| *raw != 0).map(Stamp::from_raw),
            forced: flags & FLAG_FORCED != 0,
            deleting: flags & FLAG_DELETING != 0,
            link: (!link.is_empty()).then(|| std::ffi::OsStr::from_bytes(link).into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use hr_common::error::{Classify, ErrorKind};

    use super::*;

    fn record() -> Record {
        Record {
            id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
            name: "fix-login".into(),
            state: WorktreeState::Live,
            tier: Tier::Privileged,
            slot: Slot::new(7),
            view: View { contract: 1, uid: 1000, gid: 1000 },
            base: Oid::from_bytes([0xee; 20]),
            root_tree: Oid::from_bytes([0x11; 20]),
            creation_epoch: Epoch(0xdead_beef),
            creation_stamp: Stamp::from_ctime_ns(1_700_000_000_000_000_000),
            created_unix_ms: 1_700_000_000_000,
            guard_stamp: None,
            attach_stamp: Some(Stamp::from_ctime_ns(1_700_000_000_000_000_000)),
            forced: false,
            deleting: false,
            link: Some("/home/agent/work".into()),
        }
    }

    #[test]
    fn records_round_trip() {
        let full = record();
        assert_eq!(Record::decode(&full.encode()).unwrap(), full);
        let parked = Record {
            state: WorktreeState::Parked,
            slot: None,
            link: None,
            guard_stamp: Some(Stamp::from_ctime_ns(5_000)),
            ..record()
        };
        let bytes = parked.encode();
        assert_eq!(bytes.len(), 152 + "fix-login".len() + 8);
        assert_eq!(Record::decode(&bytes).unwrap(), parked);
        let reaping = Record {
            state: WorktreeState::Removing,
            forced: true,
            deleting: true,
            attach_stamp: None,
            ..record()
        };
        assert_eq!(Record::decode(&reaping.encode()).unwrap(), reaping);
    }

    #[test]
    fn every_damaged_byte_and_every_short_file_is_refused() {
        let bytes = record().encode();
        for cut in 0..bytes.len() {
            assert!(Record::decode(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        for flip in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[flip] ^= 0x40;
            let error = Record::decode(&damaged).unwrap_err();
            assert!(
                matches!(error.kind(), ErrorKind::Corrupt | ErrorKind::Unsupported),
                "byte {flip}"
            );
        }
    }

    #[test]
    fn names_are_checked() {
        for good in ["a", "fix-login", "v1.2_x", &"n".repeat(64)] {
            assert!(Record::valid_name(good), "{good}");
        }
        for bad in ["", ".", "..", "a/b", "a b", "naïve", &"n".repeat(65)] {
            assert!(!Record::valid_name(bad), "{bad}");
        }
    }
}
