//! Identities: views, snapshots, worktrees, slots, tiers and states.
//!
//! Every type here has one text form, used in paths, tokens, events and
//! the CLI, and parses back from exactly that form.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use hr_core::{Oid, Owner};

/// Why a text form was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdParseError {
    /// Not of the form `v<version>-<uid>-<gid>` in canonical decimal.
    #[error("{0:?} is not a view name (v<version>-<uid>-<gid>)")]
    View(String),
    /// Not 26 Crockford base32 characters with a first character of 0 to 7.
    #[error("{0:?} is not a worktree id (26 Crockford base32 characters)")]
    WorktreeId(String),
    /// Not `s` followed by three decimal digits.
    #[error("{0:?} is not a slot (s000 to s999)")]
    Slot(String),
    /// Not `<view>/<40 hex digits>`.
    #[error("{0:?} is not a snapshot (<view>/<commit>)")]
    Snapshot(String),
    /// Not one of the names of the enum.
    #[error("{0:?} is not a known {1}")]
    Name(String, &'static str),
}

/// One stat contract version and one owner (architecture, section 4.1).
///
/// The text form `v<contract version>-<uid>-<gid>` is a directory level of
/// snapfs and part of every template key. Two worktrees with the same view
/// see byte-identical `lstat` results for a clean path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct View {
    /// `hr_core::STAT_CONTRACT_VERSION` of the release that made it.
    pub contract: u32,
    /// The owner every clean path reports.
    pub uid: u32,
    /// The group every clean path reports.
    pub gid: u32,
}

impl View {
    /// The view of the current contract version for one owner.
    #[must_use]
    pub const fn current(owner: Owner) -> View {
        View { contract: hr_core::STAT_CONTRACT_VERSION, uid: owner.uid, gid: owner.gid }
    }

    /// The owner as hr-core's stat functions take it.
    #[must_use]
    pub const fn owner(&self) -> Owner {
        Owner { uid: self.uid, gid: self.gid }
    }
}

impl fmt::Display for View {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}-{}-{}", self.contract, self.uid, self.gid)
    }
}

impl FromStr for View {
    type Err = IdParseError;

    fn from_str(text: &str) -> Result<View, IdParseError> {
        let bad = || IdParseError::View(text.to_owned());
        let rest = text.strip_prefix('v').ok_or_else(bad)?;
        let mut parts = rest.split('-');
        let mut next = || -> Result<u32, IdParseError> {
            let part = parts.next().ok_or_else(bad)?;
            let value: u32 = part.parse().map_err(|_| bad())?;
            // Canonical decimal only: one view has one directory name.
            if value.to_string() == part { Ok(value) } else { Err(bad()) }
        };
        let view = View { contract: next()?, uid: next()?, gid: next()? };
        if parts.next().is_some() {
            return Err(bad());
        }
        Ok(view)
    }
}

/// The immutable tree of one commit in one view: the directory
/// `<snap mount>/<view>/<commit oid>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SnapshotId {
    /// The view.
    pub view: View,
    /// The commit.
    pub commit: Oid,
}

impl SnapshotId {
    /// The snapshot's directory below the snap mount: the overlay's lower.
    #[must_use]
    pub fn path(&self, snap_mount: &Path) -> PathBuf {
        snap_mount.join(self.view.to_string()).join(self.commit.to_string())
    }
}

impl fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.view, self.commit)
    }
}

impl FromStr for SnapshotId {
    type Err = IdParseError;

    fn from_str(text: &str) -> Result<SnapshotId, IdParseError> {
        let bad = || IdParseError::Snapshot(text.to_owned());
        let (view, commit) = text.split_once('/').ok_or_else(bad)?;
        Ok(SnapshotId { view: view.parse()?, commit: commit.parse().map_err(|_| bad())? })
    }
}

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// A worktree's permanent id: a ULID, 48 bits of milliseconds since the
/// Unix epoch and 80 random bits.
///
/// The text form is 26 upper-case Crockford base32 characters. It has one
/// length, so a token or a path that holds it can be patched in place
/// (architecture, section 7.3). Ids sort by creation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorktreeId([u8; 16]);

impl WorktreeId {
    /// Length of the text form.
    pub const TEXT_LEN: usize = 26;

    /// The id of no worktree: the placeholder in an index template's token
    /// until delivery patches the real id in.
    pub const PLACEHOLDER: WorktreeId = WorktreeId([0; 16]);

    /// An id from its 16 bytes, most significant first.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> WorktreeId {
        WorktreeId(bytes)
    }

    /// The 16 bytes, most significant first.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Milliseconds since the Unix epoch at creation.
    #[must_use]
    pub fn unix_ms(&self) -> u64 {
        self.0[..6].iter().fold(0, |ms, byte| (ms << 8) | u64::from(*byte))
    }

    /// The text form as bytes, with no allocation.
    #[must_use]
    pub fn to_text(&self) -> [u8; 26] {
        let value = u128::from_be_bytes(self.0);
        let mut out = [0u8; 26];
        for (i, slot) in out.iter_mut().enumerate() {
            let shift = 5 * (25 - i);
            *slot = CROCKFORD[((value >> shift) & 31) as usize];
        }
        out
    }

    /// Parse the text form. Lower case is accepted; the letters Crockford
    /// leaves out (I, L, O, U) are not.
    pub fn from_text(text: &[u8]) -> Result<WorktreeId, IdParseError> {
        let bad = || IdParseError::WorktreeId(String::from_utf8_lossy(text).into_owned());
        if text.len() != Self::TEXT_LEN {
            return Err(bad());
        }
        let mut value: u128 = 0;
        for (i, byte) in text.iter().enumerate() {
            let upper = byte.to_ascii_uppercase();
            let digit = CROCKFORD.iter().position(|c| *c == upper).ok_or_else(bad)?;
            // 26 characters hold 130 bits; the first may only use 3.
            if i == 0 && digit > 7 {
                return Err(bad());
            }
            value = (value << 5) | digit as u128;
        }
        Ok(WorktreeId(value.to_be_bytes()))
    }
}

impl fmt::Display for WorktreeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = self.to_text();
        // Crockford base32 is ASCII.
        f.write_str(std::str::from_utf8(&text).map_err(|_| fmt::Error)?)
    }
}

impl FromStr for WorktreeId {
    type Err = IdParseError;

    fn from_str(text: &str) -> Result<WorktreeId, IdParseError> {
        WorktreeId::from_text(text.as_bytes())
    }
}

/// Makes worktree ids without a system call per id.
///
/// The agent seeds one generator at start with 80 random bits. Within one
/// millisecond, and whenever the clock does not advance, the random part
/// is incremented, so ids from one generator are strictly increasing.
#[derive(Debug, Clone)]
pub struct UlidGenerator {
    last_ms: u64,
    random: u128,
}

impl UlidGenerator {
    /// A generator from 80 random bits (the low 80 bits of `seed`).
    #[must_use]
    pub const fn new(seed: u128) -> UlidGenerator {
        UlidGenerator { last_ms: 0, random: seed & ((1 << 80) - 1) }
    }

    /// The next id, for a creation at `unix_ms`.
    pub fn next_id(&mut self, unix_ms: u64) -> WorktreeId {
        let mut ms = unix_ms.max(self.last_ms) & ((1 << 48) - 1);
        if ms == self.last_ms {
            self.random = (self.random + 1) & ((1 << 80) - 1);
            if self.random == 0 {
                // The random part wrapped: borrow one millisecond from the
                // future, so that the id still exceeds the last one.
                ms += 1;
            }
        }
        self.last_ms = ms;
        WorktreeId(((u128::from(ms) << 80) | self.random).to_be_bytes())
    }
}

/// A fixed mount path of one length, `<slot root>/s000` to `s999`
/// (architecture, section 4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Slot(u16);

impl Slot {
    /// Number of slots on a node.
    pub const COUNT: u16 = 1000;

    /// The slot reserved for baking index templates. Never handed out.
    pub const TEMPLATE: Slot = Slot(999);

    /// A slot by number, `None` at or above [`Slot::COUNT`].
    #[must_use]
    pub const fn new(number: u16) -> Option<Slot> {
        if number < Self::COUNT { Some(Slot(number)) } else { None }
    }

    /// The slot's number.
    #[must_use]
    pub const fn number(self) -> u16 {
        self.0
    }

    /// The mount path of this slot. Every slot path below one root has the
    /// same length, which is what lets one template serve every slot.
    #[must_use]
    pub fn path(self, slot_root: &Path) -> PathBuf {
        slot_root.join(self.to_string())
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "s{:03}", self.0)
    }
}

impl FromStr for Slot {
    type Err = IdParseError;

    fn from_str(text: &str) -> Result<Slot, IdParseError> {
        let bad = || IdParseError::Slot(text.to_owned());
        let digits = text.strip_prefix('s').ok_or_else(bad)?;
        if digits.len() != 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        Slot::new(digits.parse().map_err(|_| bad())?).ok_or_else(bad)
    }
}

/// The capability tier a worktree was made in (architecture, section 6.4).
/// A tier never changes under a live worktree.
///
/// The architecture's third tier, plain, is stock `git worktree add`: no
/// hyperrepo mount, no record and no code path here, so it is not a value
/// of this type. A node on which neither tier can run has no tier
/// (`Option<Tier>` is `None`) and refuses `hr create`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Tier {
    /// Root agent, kernel overlay with `redirect_dir=on`, trusted xattrs.
    Privileged = 1,
    /// User and mount namespace, overlay with `userxattr`.
    Rootless = 2,
}

impl Tier {
    /// The stable lower-case name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Tier::Privileged => "privileged",
            Tier::Rootless => "rootless",
        }
    }

    /// The tier for a record byte.
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<Tier> {
        match raw {
            1 => Some(Tier::Privileged),
            2 => Some(Tier::Rootless),
            _ => None,
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Tier {
    type Err = IdParseError;

    fn from_str(text: &str) -> Result<Tier, IdParseError> {
        [Tier::Privileged, Tier::Rootless]
            .into_iter()
            .find(|tier| tier.name() == text)
            .ok_or_else(|| IdParseError::Name(text.to_owned(), "tier"))
    }
}

/// The state of a worktree record (architecture, section 4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WorktreeState {
    /// Being created: written in the second step of create and replaced
    /// by `Live` in the last. A record in this state after a crash belongs
    /// to a worktree that may or may not have been handed out; attach
    /// decides by what the upper holds (section 7.2).
    Creating = 1,
    /// Mounted at its slot, or mountable there by attach.
    Live = 2,
    /// Unmounted and kept: removal found work, or the user detached it.
    /// Holds no slot. `hr attach <id>` makes it live again.
    Parked = 3,
    /// Forcibly removed while busy. Its upper is deleted after the next
    /// boot, when no overlay of it can be alive.
    Condemned = 4,
    /// A removal was accepted and its reap is not finished: the slot is
    /// free or about to be, a hold mount may keep the overlay alive, and
    /// the upper may be half deleted. Attach never mounts it; agent start
    /// resumes the reap (`hr_worktree::lifecycle`, "Remove").
    Removing = 5,
}

impl WorktreeState {
    /// The stable lower-case name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            WorktreeState::Creating => "creating",
            WorktreeState::Live => "live",
            WorktreeState::Parked => "parked",
            WorktreeState::Condemned => "condemned",
            WorktreeState::Removing => "removing",
        }
    }

    /// The state for a record byte.
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<WorktreeState> {
        match raw {
            1 => Some(WorktreeState::Creating),
            2 => Some(WorktreeState::Live),
            3 => Some(WorktreeState::Parked),
            4 => Some(WorktreeState::Condemned),
            5 => Some(WorktreeState::Removing),
            _ => None,
        }
    }
}

impl fmt::Display for WorktreeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for WorktreeState {
    type Err = IdParseError;

    fn from_str(text: &str) -> Result<WorktreeState, IdParseError> {
        [
            WorktreeState::Creating,
            WorktreeState::Live,
            WorktreeState::Parked,
            WorktreeState::Condemned,
            WorktreeState::Removing,
        ]
        .into_iter()
        .find(|state| state.name() == text)
        .ok_or_else(|| IdParseError::Name(text.to_owned(), "worktree state"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_text_round_trips_and_is_canonical() {
        let view = View { contract: 1, uid: 1000, gid: 1001 };
        assert_eq!(view.to_string(), "v1-1000-1001");
        assert_eq!("v1-1000-1001".parse::<View>().unwrap(), view);
        for bad in
            ["1-1000-1001", "v1-1000", "v1-1000-1001-5", "v01-1000-1001", "v1-+5-0", "v1--1-0"]
        {
            assert!(bad.parse::<View>().is_err(), "{bad}");
        }
    }

    #[test]
    fn worktree_id_text_round_trips() {
        // The example of the ULID specification.
        let id: WorktreeId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
        assert_eq!(id.to_string(), "01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(id.unix_ms(), 1_469_922_850_259);
        assert_eq!("01arz3ndektsv4rrffq69g5fav".parse::<WorktreeId>().unwrap(), id);
        assert_eq!(WorktreeId::PLACEHOLDER.to_string(), "0".repeat(26));
        for bad in [
            "",
            "01ARZ3NDEKTSV4RRFFQ69G5FA",
            "81ARZ3NDEKTSV4RRFFQ69G5FAV",
            "01ARZ3NDEKTSV4RRFFQ69G5FAU",
        ] {
            assert!(bad.parse::<WorktreeId>().is_err(), "{bad}");
        }
    }

    #[test]
    fn generated_ids_increase_even_when_the_clock_does_not() {
        let mut generator = UlidGenerator::new(u128::MAX);
        let mut last = generator.next_id(1_000);
        for ms in [1_000, 1_000, 999, 1_001, 1_001, 5] {
            let next = generator.next_id(ms);
            assert!(next > last, "{next} after {last}");
            last = next;
        }
        assert_eq!(last.unix_ms(), 1_001);
    }

    #[test]
    fn slot_paths_have_one_length() {
        let root = Path::new("/hr/wt");
        let first = Slot::new(0).unwrap().path(root);
        let last = Slot::new(999).unwrap().path(root);
        assert_eq!(first, Path::new("/hr/wt/s000"));
        assert_eq!(first.as_os_str().len(), last.as_os_str().len());
        assert!(Slot::new(1000).is_none());
        assert_eq!("s007".parse::<Slot>().unwrap().number(), 7);
        for bad in ["7", "s7", "s0007", "s-01", "S007"] {
            assert!(bad.parse::<Slot>().is_err(), "{bad}");
        }
    }

    #[test]
    fn snapshot_path_is_view_then_commit() {
        let commit: Oid = "deadbeef00000000000000000000000000000000".parse().unwrap();
        let snapshot = SnapshotId { view: View { contract: 1, uid: 0, gid: 0 }, commit };
        assert_eq!(
            snapshot.path(Path::new("/run/hyperrepo/snap")),
            Path::new("/run/hyperrepo/snap/v1-0-0/deadbeef00000000000000000000000000000000")
        );
        assert_eq!(snapshot.to_string().parse::<SnapshotId>().unwrap(), snapshot);
    }

    #[test]
    fn names_round_trip() {
        for tier in [Tier::Privileged, Tier::Rootless] {
            assert_eq!(tier.name().parse::<Tier>().unwrap(), tier);
            assert_eq!(Tier::from_u8(tier as u8), Some(tier));
        }
        for raw in 1..=5u8 {
            let state = WorktreeState::from_u8(raw).unwrap();
            assert_eq!(state.name().parse::<WorktreeState>().unwrap(), state);
        }
        assert_eq!(WorktreeState::from_u8(0), None);
    }
}
