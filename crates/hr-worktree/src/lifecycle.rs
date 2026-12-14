//! Create, remove, fork, attach, detach, eject, salvage.
//!
//! One [`Lifecycle`] per volume, owned by the agent. Every operation is
//! synchronous and runs on the calling thread. Operations on different
//! worktrees run in parallel.
//!
//! ## Locks and claims
//!
//! The lock rule of a node has one home,
//! `docs/design/02-crates-and-interfaces.md`, section 11: **no mutex is
//! held across a network call, a snapfs call, a git subprocess or a store
//! commit.** Here that means:
//!
//! - the index of records, names, slots and claims is one mutex, held
//!   for map updates only; the mutex of a worktree that the agent holds
//!   for one hook walk is the agent's own;
//! - an operation on a worktree (create, the removal guard, reap, fork,
//!   attach, detach) holds the worktree's **claim**: a flag set under
//!   the mutex and cleared when the operation ends. A second operation
//!   on a claimed worktree is refused with [`WorktreeError::Claimed`];
//!   hook answers are not operations and go on.
//! - every git subprocess started while a claim is held runs with
//!   [`crate::git::NO_HOOK`]: git calls the hook when it loads an index
//!   that carries the fsmonitor extension, and the removal guard must see
//!   the tree without the hook in any case.
//!
//! ## Create (architecture, sections 7.2 and 11.1)
//!
//! Precondition, the agent's to keep: the snapshot directory is visible
//! (the commit is live on the node, or the agent holds a pin from
//! `EnsureSnapshot`), the node mirror holds the commit, and the tree
//! store handle in [`Deps`] has seen the commit's trees: a read-only
//! handle sees the runs that existed when it was opened or last
//! refreshed, so after every successful `EnsureSnapshot` the agent calls
//! `TreeStore::refresh` before it calls [`Lifecycle::create`].
//!
//! 1. Claim a slot and an id; with `--branch`, check the branch with
//!    stock `git worktree list --porcelain` and create it with stock
//!    `git update-ref` and an empty old value.
//! 2. Make `wt/<id>/` with `upper/`, `work/`, one empty directory per
//!    top-level directory of the snapshot (mode and mtime from the
//!    contract), the seen set's header and the cookie; stat the cookie;
//!    write the record in state `creating`.
//! 3. Write the gitdir and the `.git` file.
//! 4. Mount the overlay, and look every top-level directory up once
//!    through it.
//! 5. Deliver the template, or write the native index.
//! 6. Take the creation stamp (below), write the record in state `live`
//!    with it, make the symlink, return.
//!
//! The mount comes before the index, which the design lists the other
//! way round: see the creation stamp below. A worktree is nobody's
//! before the reply, so the order of the two is not seen from outside;
//! a crash between them leaves a `creating` record with an overlay and
//! no index, which attach settles like every `creating` record.
//!
//! No step syncs, and no step does work per tracked file
//! (B-CREATE-PERFILE-OPS). A failure at any step removes what the steps
//! before it made, in reverse order, the record last, and frees the
//! slot. A crash at any step leaves a `creating` record, which attach
//! handles; without the record of step 2 a crash after the mount would
//! leave an overlay at a slot the rebuilt table calls free.
//!
//! **The creation stamp.** The creation token stands for it, and the
//! first status of a new worktree must get an empty answer (B-R0,
//! B-STATUS-CLEAN-WRITES, B-SLASH-SHARE). Creation itself changed the
//! upper root and the top-level directories, and so do the mount and
//! the first lookup of each of those directories through it (the kernel
//! writes its attributes then). The stamp must lead the change time of
//! the root and of every one of those directories by more than
//! `hr_track::judge::STAMP_SLACK_NS`, or rules 2 and 5 name them and
//! the answer is not empty. Step 4 therefore looks every top-level
//! directory up once through the mount, and step 6 reads the latest
//! change time among them and the root and touches the cookie. It
//! reads the `.git` file of step 3 with them: no rule names that file,
//! but the reap of a removal looks at every entry of the upper for a
//! change since the guard's stamp, which is a later touch of the same
//! cookie (`creation_stamp`). Step 5
//! lies between: delivering the index of a large tree takes several
//! times the slack (0.6 ms for the monorepo's 8 MB against 0.15 ms
//! [measured: rig, 2026-11-21, n=100]), so the stamp leads with no
//! wait. With the index before the mount every creation slept for the
//! slack (0.3 ms at the median, same run). The cookie was
//! stat-ed in step 2, so a kernel with multigrain time stamps (6.13)
//! gives its next change a fine-grained time. When the distance is not
//! there (a small index), step 6 sleeps for what is missing and touches
//! again, and counts `create.stamp_waits`; with fine-grained time stamps
//! that one short wait is enough. When the stamp then still carries the tick of
//! what creation wrote (coarse time stamps, before 6.13 or on a file
//! system without them), it waits once more, for 10 ms, which is longer
//! than any tick. After two waits it stops waiting: the worktree is
//! made all the same, and its first answer is `/`, which is slow and
//! correct. The stamp is taken before the reply, so a change by the
//! caller is never older than it.
//!
//! **The symlink.** `--link` makes a symlink to the slot. An existing
//! symlink at that path that points into the slot root is replaced, by
//! rename; anything else there refuses the create. A removal deletes the
//! symlink only if it still points at the removed worktree's slot.
//!
//! ## Remove (section 4.3)
//!
//! Under the worktree's claim:
//!
//! 1. Guard, skipped with force: touch the cookie (the guard stamp),
//!    then refuse on uncommitted, untracked or unpushed work. The
//!    judgment is stock git with the hook and the untracked cache off:
//!    `git status --porcelain=v2` must print nothing on stdout and
//!    nothing on stderr, and `git rev-list -n 1 HEAD --not
//!    --remotes=origin` must print nothing (HEAD is reachable from a
//!    remote-tracking ref).
//! 2. Write the record in state `removing`, with the guard stamp or the
//!    forced flag: by rename, not synced.
//! 3. Bind the overlay to the hold directory.
//! 4. Plain unmount of the slot. Busy refuses: the hold is released and
//!    the record goes back to `live`. Success frees name and slot and
//!    returns [`Removal`] to the caller.
//!
//! Success does not free the branch. The gitdir stays in the common
//! dir's `worktrees/` until the reap deletes it (step 8), so until then
//! stock git lists the worktree and its branch, and a creation with
//! that branch is refused (`worktree.branch_in_use`). The reap can
//! still keep the worktree (parked, condemned), with an overlay that
//! lives on in a mount namespace out of sight and a user who runs git
//! in it: a kept worktree must be the only one on its branch
//! (INV-STD-LAYOUT), and only stock git changes the git state of a
//! worktree in use (ADR 0018). Freeing the branch with the answer is a
//! decision for ADR 0032.
//!
//! With force and a busy mount: detach lazily and write `condemned`.
//! The upper of a condemned worktree is deleted when its overlay can no
//! longer be alive, and that is checked, not assumed: the condemning
//! writes an empty file `wt/<id>/condemned.<boot id>`, and
//! [`Lifecycle::delete_condemned`] deletes a worktree when that file
//! names another boot than the current one, or when the kernel says
//! that nothing uses the upper any more (`Mounter::upper_in_use`): the
//! process that kept the mount busy has left.
//!
//! The guard's stamp is only as good as the clock between the guard
//! and the unmount: a backward step in that window can give late work
//! a change time before the stamp. Remove reads the epoch binding
//! before the guard and checks it after the unmount; when it does not
//! hold, the record is written without a guard stamp, and a `removing`
//! record that is not forced and has no guard stamp is parked.
//!
//! [`Lifecycle::reap`], on the agent's reap worker, finishes it:
//!
//! 5. Unless forced: walk the upper for entries changed since the guard
//!    stamp (`hr_track::rules::changed_since`). A hit, or a guard stamp
//!    that cannot vouch (above), parks the worktree: the hold is
//!    released and the record becomes `parked`.
//! 6. Unmount the hold, which pays the sync and ends the superblock,
//!    unless a mount namespace this process does not see keeps it: a
//!    process that made itself a private copy of the mount table while
//!    the worktree was mounted has an overlay that no unmount here
//!    reaches. `Mounter::upper_in_use` asks the kernel; a yes condemns
//!    the worktree ([`Reaped::Condemned`]) and nothing is deleted.
//! 7. Write the record with the `deleting` flag and sync it, file and
//!    directory.
//! 8. Delete the upper and the work directory, delete the gitdir
//!    (`gitdir::remove_gitdir`), delete the seen set and the cookie,
//!    then the record, then `wt/<id>/`.
//!
//! The gitdir is deleted by path and not by stock `git worktree prune`:
//! by the time the reaper runs, the slot may carry another worktree, so
//! git finds a `.git` file at the path the old gitdir names and keeps
//! the directory; and a prune looks at every gitdir of the common dir
//! and deletes any that lost its `locked` file to a power loss.
//!
//! No upper is deleted while its overlay may be alive, and no deletion
//! starts before the record that says so is on disk (INV-NO-WORK-LOST).
//!
//! **Resuming.** The reap queue is in the agent's memory, so a removal
//! that was answered and not reaped must be found again from the disk.
//! [`Lifecycle::load`] returns a [`ReapJob`] for every `removing` record,
//! and the agent runs them before it attaches anything. `reap` decides
//! by what it finds:
//!
//! | Record | Slot still carries its overlay | Hold mounted | `reap` does |
//! | --- | --- | --- | --- |
//! | `removing` | yes | either | the removal was never answered: release the hold, record back to `live` ([`Reaped::RolledBack`]) |
//! | `removing` | no | yes | steps 5 to 8 |
//! | `removing`, not `deleting`, not forced | no | no | the hold was lost with a reboot or a crash before step 7: park |
//! | `removing`, forced, not `deleting` | no | no | steps 7 and 8 |
//! | `removing`, `deleting` | no | no | step 8 |
//!
//! ## Attach (section 4.3)
//!
//! Per record in state `live` (or the one parked record named): refuse a
//! slot that still carries an overlay of an earlier session
//! (`Mounter::overlay_alive`: one lookup through the overlay, because
//! the lower's path answers again as soon as a new session is mounted
//! there); refuse while `<run>/hold/<id>` is a mount
//! ([`WorktreeError::HoldAlive`]: an overlay of this upper is alive and
//! a second one over the same upper is undefined behaviour); refuse
//! while the kernel says the upper is in use by an overlay this process
//! cannot see ([`WorktreeError::OverlayAlive`], `Mounter::upper_in_use`);
//! check the snapshot is visible; check the base and every local branch tip
//! resolve (stock git, once per call; what they reach beyond the tip is
//! the mirror's to hold, and the agent fetches it first); strip origin
//! attributes from what changed in the upper since the record's attach
//! stamp; mount; write the record with the new attach stamp. `removing`
//! and `condemned` records are never mounted.
//!
//! A parked worktree comes back at the lowest free slot, and its gitdir
//! is pointed at that slot before the mount (`gitdir::set_slot_path`).
//!
//! Stock git refuses a repository that belongs to another user, root
//! included. Every git call of a lifecycle that runs as root is made as
//! the owner: of the worktree's view in a worktree, of the repository
//! (`repo.owner_uid`) in the common dir ([`Lifecycle::git_user`]).
//!
//! A `creating` record, and a record that is absent, empty or short,
//! is a crash during create: when the upper holds no more than creation
//! wrote, what create made is removed; when it holds more, the worktree
//! was handed out, and it is never deleted. With a `creating` record its
//! gitdir is completed (the files that are absent; a HEAD that exists is
//! git's and stays) and an index that stock git could not read is
//! replaced by a native index with a token that is never current.
//! Without a readable record nothing can be rebuilt: the directory is
//! kept, reported, and `hr salvage` copies the work out.
//!
//! ## The attach instance
//!
//! [`Lifecycle::load`] reads `<run>/attach`, or draws a random number
//! and writes it there when the file is absent. Every seen-set epoch is
//! bound to it (`hr_track::judge::EpochBinding`). [`Lifecycle::detach`]
//! removes the file after the last unmount and the sync, so the next
//! load starts new epochs: between a detach and the next attach the
//! volume's unsynced pages may be gone. The agent passes the number to
//! every `EpochBinding`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use hr_api::Config;
use hr_api::control::{Step, WorktreeRef};
use hr_api::event::{Event, EventSink};
use hr_common::clock::Clock;
use hr_common::durable::{self, Durability};
use hr_common::layout::{RunLayout, VolumeLayout};
use hr_common::{
    Counter, Counters, Epoch, Slot, SnapshotId, Tier, UlidGenerator, WorktreeId, WorktreeState,
};
use hr_core::Oid;
use hr_store::TreeStore;
use hr_track::judge::EpochBinding;

use crate::WorktreeError;
use crate::git::{GitCall, GitError, GitOutput, GitRunner, NO_HOOK};
use crate::gitdir;
use crate::mount::{Mounter, OverlaySpec};
use crate::record::Record;
use crate::slots::SlotTable;
use crate::template::{TemplateCache, TemplateEnv};

mod attach;
mod create;
mod escape;
mod remove;
#[cfg(test)]
mod tests;

pub use escape::{SALVAGE_DELETED, eject, find_record, salvage};

/// How often an epoch binding is tried before the clock is called
/// unsteady; each try is up to eight readings.
const BINDING_TRIES: u32 = 3;

/// The process name in the events a lifecycle emits.
const PROCESS: &str = "hyperrepod";

/// The names of the timed steps of a removal up to its reply, in
/// order. The steps of a creation are `hr_api::event::step`.
pub mod remove_step {
    /// The guard: the stamp, stock `git status` and the unpushed check.
    pub const GUARD: &str = "guard";
    /// The record in state `removing`.
    pub const RECORD: &str = "record";
    /// The hold mount.
    pub const HOLD: &str = "hold";
    /// The plain unmount of the slot.
    pub const UNMOUNT: &str = "unmount";
}

/// What a lifecycle is built from.
pub struct Deps {
    /// The configuration.
    pub config: Config,
    /// The mount calls.
    pub mounter: Arc<dyn Mounter>,
    /// Stock git.
    pub git: Arc<dyn GitRunner>,
    /// Tree records, read-only (`TreeStore::open_read_only`): the walk
    /// behind a native index and the top-level directories of a snapshot.
    /// The agent refreshes it after every `EnsureSnapshot` (see
    /// "Create").
    pub trees: Arc<TreeStore>,
    /// The clock.
    pub clock: Arc<dyn Clock>,
    /// The agent's counters.
    pub counters: Arc<Counters>,
    /// The agent's event sink.
    pub events: Arc<dyn EventSink>,
}

impl std::fmt::Debug for Deps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Deps").field("volume", &self.config.volume.path).finish_non_exhaustive()
    }
}

/// A creation request, after the agent resolved the base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSpec {
    /// The tier to make it in: the one the agent's probe found. Stored
    /// in the record; attach mounts every record in its own tier, so a
    /// lifecycle needs no tier to serve what exists.
    pub tier: Tier,
    /// The snapshot to mount: view and commit.
    pub snapshot: SnapshotId,
    /// The commit's root tree.
    pub root_tree: Oid,
    /// A branch for HEAD, or `None` for a detached HEAD.
    pub branch: Option<String>,
    /// The worktree's name, or `None` for the id.
    pub name: Option<String>,
    /// A symlink the caller wants at this path.
    pub link: Option<PathBuf>,
}

/// A new worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    /// Its record.
    pub record: Record,
    /// Whether the index came from a template.
    pub template_hit: bool,
    /// The timed steps, named by `hr_api::event::step`.
    pub steps: Vec<Step>,
}

/// A removal that was answered: the slot is free, the rest is the
/// reaper's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    /// The record as it was.
    pub record: Record,
    /// A forced removal found the mount busy, detached it lazily and
    /// condemned the worktree: [`Lifecycle::delete_condemned`] deletes it
    /// when the last process inside has left.
    pub condemned: bool,
    /// The timed steps up to here, named by [`remove_step`].
    pub steps: Vec<Step>,
    /// The work left for [`Lifecycle::reap`]; `None` when condemned.
    pub reap: Option<ReapJob>,
}

/// The second half of a removal, run off the request path. It names a
/// record in state `removing`; everything else is read from the record,
/// the mount table and `<run>/hold/<id>`, so a job rebuilt after an
/// agent restart is the same job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReapJob {
    /// The worktree.
    pub id: WorktreeId,
}

/// How a reap ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reaped {
    /// The upper, the gitdir and the record are gone.
    Deleted,
    /// Work arrived after the guard, the epoch changed, or the hold was
    /// lost before the deletion began: the worktree is kept, listed, and
    /// mountable with `hr attach <id>`.
    Parked,
    /// The removal had not been answered when the agent stopped: the
    /// overlay is still at its slot and the record is `live` again.
    RolledBack,
    /// An overlay of the upper is still alive in a mount namespace this
    /// process does not see: nothing is deleted, the record is
    /// `condemned`, and [`Lifecycle::delete_condemned`] deletes it when
    /// that overlay is gone.
    Condemned,
}

/// What [`Lifecycle::load`] found on a volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    /// Every readable record, by id.
    pub records: Vec<Record>,
    /// One job per record in state `removing`: to be reaped before
    /// anything is attached.
    pub reaps: Vec<ReapJob>,
    /// `wt/<id>` directories without a readable record. Kept; attach
    /// decides by their uppers.
    pub unreadable: Vec<PathBuf>,
    /// The volume attach instance.
    pub attach: u64,
    /// Whether this load drew a new attach instance: every seen-set
    /// epoch of the volume ends.
    pub new_attach: bool,
}

/// What [`Lifecycle::detach`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detached {
    /// Worktrees unmounted.
    pub unmounted: u32,
    /// Worktrees whose mount was busy and stayed, or whose unfinished
    /// removal still holds a mount. When this is not empty the volume is
    /// not detached: nothing was synced for good and the attach instance
    /// is kept.
    pub busy: Vec<WorktreeId>,
}

/// The outcome of attaching one record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attached {
    /// Mounted at its slot.
    Mounted(Record),
    /// Already mounted over the current session: nothing to do.
    AlreadyMounted(Record),
    /// Not mounted, and why: the stable code of the reason
    /// (`hr_common::Classify::code`), a colon and a space, and the
    /// message. The upper is untouched, except for a creation that never
    /// finished and whose upper holds no more than creation wrote: that
    /// one is removed (code `worktree.creation_undone`).
    Refused(WorktreeId, String),
}

/// The code of an [`Attached::Refused`] for a creation that attach
/// removed.
pub const CREATION_UNDONE: &str = "worktree.creation_undone";

/// The code of an [`Attached::Refused`] for a directory without a
/// readable record whose upper holds work.
pub const RECORD_UNREADABLE: &str = "worktree.record_unreadable";

/// The code of an [`Attached::Refused`] for a record whose slot another
/// record names too.
pub const SLOT_CONFLICT: &str = "worktree.slot_conflict";

/// Change times and waits, as creation's stamp rule needs them. The
/// default reads the file system and sleeps; a test passes one that
/// answers from a manual clock with a coarse tick
/// ([`Lifecycle::with_stamps`]).
pub trait StampSource: Send + Sync {
    /// Touch the cookie, creating it when absent, and return its new
    /// change time in nanoseconds since the Unix epoch.
    fn touch(&self, cookie: &Path) -> std::io::Result<u64>;

    /// The change time of `path`, not following a symlink.
    fn ctime_ns(&self, path: &Path) -> std::io::Result<u64>;

    /// Let this much time pass.
    fn sleep(&self, ns: u64);
}

/// The change times of the file system, and real sleeps.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileStamps;

fn ctime_of(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    u64::try_from(meta.ctime()).unwrap_or(0) * 1_000_000_000
        + u64::try_from(meta.ctime_nsec()).unwrap_or(0)
}

impl StampSource for FileStamps {
    fn touch(&self, cookie: &Path) -> std::io::Result<u64> {
        let file =
            std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(cookie)?;
        file.set_modified(std::time::SystemTime::now())?;
        Ok(ctime_of(&file.metadata()?))
    }

    fn ctime_ns(&self, path: &Path) -> std::io::Result<u64> {
        Ok(ctime_of(&std::fs::symlink_metadata(path)?))
    }

    fn sleep(&self, ns: u64) {
        std::thread::sleep(std::time::Duration::from_nanos(ns));
    }
}

/// One worktree in memory.
#[derive(Debug, Clone)]
struct Entry {
    record: Record,
    /// The operation that holds the worktree's claim.
    claim: Option<&'static str>,
}

/// Which owners this process can give files to and run git as.
///
/// A process that makes files as uid 0 can give them away: real root to
/// anyone, the root of a user namespace to the ids the namespace maps.
/// In the one-identity namespace of the rootless tier the only owner is
/// the process's own: nothing is given away and git runs as the process
/// itself, and a view or a repository of any other owner is refused
/// before anything is made (`hr_common::identity`).
#[derive(Debug, Clone)]
struct Owners {
    /// Whether the process makes files as uid 0.
    root: bool,
    /// The owner of what the process makes.
    own: (u32, u32),
    /// The ids its user namespace maps.
    map: hr_common::IdMap,
}

impl Owners {
    /// Before `load`: nothing is given away.
    fn none() -> Owners {
        Owners { root: false, own: (0, 0), map: hr_common::IdMap::all() }
    }

    /// The owner to give files to and to run git as, or `None` when
    /// the process's own identity is the one to use: it cannot change
    /// users, or it is in a user namespace and the wanted owner is its
    /// own. On real root every owner is given, as before, its own
    /// included.
    fn give(&self, wanted: (u32, u32)) -> Option<(u32, u32)> {
        let own_in_a_namespace = !self.map.is_all() && wanted == self.own;
        (self.root && !own_in_a_namespace).then_some(wanted)
    }

    /// Refuse an owner that does not exist in this user namespace. A
    /// process that is not root gives nothing away and names no owner.
    fn check(&self, wanted: (u32, u32)) -> Result<(), WorktreeError> {
        if self.root && !self.map.maps(wanted.0, wanted.1) {
            return Err(WorktreeError::OwnerUnmapped { uid: wanted.0, gid: wanted.1 });
        }
        Ok(())
    }
}

/// The index of a volume's worktrees: records, slots, claims. Held for
/// map updates only (the lock rule of the module documentation).
#[derive(Debug)]
struct State {
    loaded: bool,
    attach: u64,
    /// Which owners the process can give files to and run git as.
    owners: Owners,
    slots: SlotTable,
    worktrees: BTreeMap<WorktreeId, Entry>,
    /// Records that name a slot another record that is not `removing`
    /// names too: kept, never attached.
    conflicts: BTreeSet<WorktreeId>,
    /// `wt/` directories without a readable record.
    unreadable: Vec<PathBuf>,
    /// Branches of creations in flight: between the check that no
    /// worktree has a branch and the gitdir that says this one has.
    branches: BTreeSet<String>,
    ids: UlidGenerator,
    random: u64,
}

impl State {
    fn empty() -> State {
        State {
            loaded: false,
            attach: 0,
            owners: Owners::none(),
            slots: SlotTable::new(),
            worktrees: BTreeMap::new(),
            conflicts: BTreeSet::new(),
            unreadable: Vec::new(),
            branches: BTreeSet::new(),
            ids: UlidGenerator::new(0),
            random: 0,
        }
    }

    /// The next value of a splitmix64 sequence seeded from the system's
    /// random source at load: epochs must differ, not be secret.
    fn random(&mut self) -> u64 {
        self.random = self.random.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.random;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn fresh_epoch(&mut self) -> Epoch {
        loop {
            let epoch = Epoch(self.random());
            if epoch.is_issuable() {
                return epoch;
            }
        }
    }
}

/// A worktree's claim, released on drop.
struct Claim<'a> {
    lifecycle: &'a Lifecycle,
    id: WorktreeId,
}

impl std::fmt::Debug for Claim<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Claim").field("id", &self.id).finish()
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if let Some(entry) = self.lifecycle.state().worktrees.get_mut(&self.id) {
            entry.claim = None;
        }
    }
}

/// A stopwatch over the steps of one operation.
#[derive(Debug)]
struct Steps {
    started: Instant,
    last: Instant,
    steps: Vec<Step>,
}

impl Steps {
    fn start() -> Steps {
        let now = Instant::now();
        Steps { started: now, last: now, steps: Vec::new() }
    }

    /// End the step that began when the last one ended.
    fn end(&mut self, name: &str) {
        let now = Instant::now();
        let dur_ns = u64::try_from(now.duration_since(self.last).as_nanos()).unwrap_or(u64::MAX);
        self.steps.push(Step { name: name.to_owned(), dur_ns });
        self.last = now;
    }

    fn total_ns(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> WorktreeError {
    let path = path.display().to_string();
    move |source| WorktreeError::Io { op, path, source }
}

/// Remove a file; absent is success.
fn remove_file(path: &Path) -> Result<(), WorktreeError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error("remove", path)(error)),
    }
}

/// Remove a directory tree; absent is success.
fn remove_tree(path: &Path) -> Result<(), WorktreeError> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error("remove", path)(error)),
    }
}

/// The reader of a worktree's upper, with the attributes of its tier.
#[cfg(target_os = "linux")]
fn upper_view(
    upper: &Path,
    tier: Tier,
) -> hr_track::upper::DirUpper<hr_track::upper::linux::KernelXattrs> {
    use hr_track::upper::linux::{KernelXattrs, XattrNamespace};
    let namespace = match tier {
        Tier::Privileged => XattrNamespace::Trusted,
        Tier::Rootless => XattrNamespace::User,
    };
    hr_track::upper::DirUpper::new(upper, KernelXattrs::new(namespace))
}

/// The reader of a worktree's upper on a system without overlays.
#[cfg(not(target_os = "linux"))]
fn upper_view(upper: &Path, _tier: Tier) -> hr_track::upper::DirUpper<hr_track::upper::NoXattrs> {
    hr_track::upper::DirUpper::new(upper, hr_track::upper::NoXattrs)
}

/// The lifecycle of the worktrees of one volume.
pub struct Lifecycle {
    deps: Deps,
    volume: VolumeLayout,
    run: RunLayout,
    templates: TemplateCache,
    stamps: Arc<dyn StampSource>,
    state: Mutex<State>,
    env: Mutex<Option<TemplateEnv>>,
    /// The step at which a test stops an operation as a crash would,
    /// or fails it.
    #[cfg(test)]
    injected: Mutex<Option<tests::Injected>>,
}

impl std::fmt::Debug for Lifecycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lifecycle").field("volume", &self.volume).finish_non_exhaustive()
    }
}

impl Lifecycle {
    /// The lifecycle of the volume named in the configuration. Reads
    /// nothing yet: [`Lifecycle::load`] scans the records, and the first
    /// operation loads when nothing did.
    #[must_use]
    pub fn new(deps: Deps) -> Lifecycle {
        let volume = VolumeLayout::of_volume(&deps.config.volume.path);
        let run = deps.config.run_layout();
        let templates = TemplateCache::new(
            &deps.config.node_layout().templates_root(),
            deps.config.store.templates_kept,
        );
        Lifecycle {
            deps,
            volume,
            run,
            templates,
            stamps: Arc::new(FileStamps),
            state: Mutex::new(State::empty()),
            env: Mutex::new(None),
            #[cfg(test)]
            injected: Mutex::new(None),
        }
    }

    /// The same lifecycle with another source of change times: for
    /// tests of the stamp rule on a coarse clock.
    #[must_use]
    pub fn with_stamps(mut self, stamps: Arc<dyn StampSource>) -> Lifecycle {
        self.stamps = stamps;
        self
    }

    /// The volume layout.
    #[must_use]
    pub fn volume(&self) -> &VolumeLayout {
        &self.volume
    }

    /// The run-time layout.
    #[must_use]
    pub fn run(&self) -> &RunLayout {
        &self.run
    }

    /// The template cache.
    #[must_use]
    pub fn templates(&self) -> &TemplateCache {
        &self.templates
    }

    /// The dependencies.
    #[must_use]
    pub fn deps(&self) -> &Deps {
        &self.deps
    }

    /// The mount path of a slot.
    #[must_use]
    pub fn slot_path(&self, slot: Slot) -> PathBuf {
        slot.path(&self.deps.config.node.slot_root)
    }

    /// The volume attach instance of the last [`Lifecycle::load`]; 0
    /// before the first.
    #[must_use]
    pub fn attach_instance(&self) -> u64 {
        self.state().attach
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ensure_loaded(&self) -> Result<(), WorktreeError> {
        if self.state().loaded { Ok(()) } else { self.load().map(|_| ()) }
    }

    /// Stop here as a crash would, or fail here, when a test asked for
    /// it.
    #[cfg(test)]
    fn checkpoint(&self, at: &'static str) -> Result<(), WorktreeError> {
        tests::checkpoint(self, at)
    }

    /// Nothing outside tests.
    #[cfg(not(test))]
    #[inline]
    #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
    fn checkpoint(&self, _at: &'static str) -> Result<(), WorktreeError> {
        Ok(())
    }

    /// The overlay of a record at a slot.
    fn overlay_spec(&self, record: &Record, slot: Slot) -> OverlaySpec {
        OverlaySpec {
            target: self.slot_path(slot),
            lower: self.run.snapshot(&record.snapshot()),
            upper: self.volume.upper(record.id),
            work: self.volume.work(record.id),
            tier: record.tier,
        }
    }

    /// Whether the record's slot carries the overlay of its upper.
    fn overlay_at_slot(&self, record: &Record) -> Result<bool, WorktreeError> {
        let Some(slot) = record.slot else { return Ok(false) };
        let info = self.deps.mounter.mounted(&self.slot_path(slot))?;
        let upper = self.volume.upper(record.id);
        Ok(info.is_some_and(|info| info.upper.as_deref() == Some(upper.as_path())))
    }

    /// The owner files of a view are given to, when this process can
    /// give files away at all.
    fn owner_of(&self, record: &Record) -> Option<(u32, u32)> {
        self.state().owners.give((record.view.uid, record.view.gid))
    }

    /// Refuse an owner that does not exist in the user namespace of
    /// this process: in the one-identity namespace of the rootless tier,
    /// every owner but the process's own. Kind `unsupported`, code
    /// `worktree.owner_unmapped`. Create, fork and attach ask before
    /// they make anything; the agent asks before it leaves the process
    /// for a view.
    pub fn check_owner(&self, uid: u32, gid: u32) -> Result<(), WorktreeError> {
        self.state().owners.check((uid, gid))
    }

    /// The owner stock git runs as in the common dir, when this process
    /// can run as another user: git refuses a repository that belongs to
    /// someone else.
    fn repo_owner(&self) -> Option<(u32, u32)> {
        let repo = &self.deps.config.repo;
        self.state().owners.give((repo.owner_uid, repo.owner_gid))
    }

    /// The user stock git must run as for this lifecycle's volume: in a
    /// worktree its owner, in the common dir (`None`) the repository's.
    /// `None` when the process cannot change users, and then it is the
    /// owner itself. For callers that run git beside the lifecycle: the
    /// agent's ignore checks, `hr doctor`.
    #[must_use]
    pub fn git_user(&self, record: Option<&Record>) -> Option<(u32, u32)> {
        match record {
            Some(record) => self.owner_of(record),
            None => self.repo_owner(),
        }
    }

    /// Take a worktree's claim for `operation`.
    fn claim(
        &self,
        id: WorktreeId,
        operation: &'static str,
    ) -> Result<(Claim<'_>, Record), WorktreeError> {
        let mut state = self.state();
        let entry =
            state.worktrees.get_mut(&id).ok_or_else(|| WorktreeError::Unknown(id.to_string()))?;
        if let Some(held) = entry.claim {
            return Err(WorktreeError::Claimed { id, operation: held });
        }
        entry.claim = Some(operation);
        Ok((Claim { lifecycle: self, id }, entry.record.clone()))
    }

    /// Publish a record: the file by rename, then the copy in memory.
    fn write_record(&self, record: &Record, durability: Durability) -> Result<(), WorktreeError> {
        durable::write_atomic(&self.volume.record(record.id), &record.encode(), durability)?;
        if let Some(entry) = self.state().worktrees.get_mut(&record.id) {
            entry.record = record.clone();
        }
        Ok(())
    }

    /// Run stock git with the hook off, as the worktree's owner.
    fn git(
        &self,
        cwd: &Path,
        args: &[&str],
        run_as: Option<(u32, u32)>,
    ) -> Result<GitOutput, WorktreeError> {
        let mut all: Vec<&str> = NO_HOOK.to_vec();
        all.extend_from_slice(args);
        Ok(self.deps.git.run(&GitCall { cwd, args: &all, env: &[], run_as })?)
    }

    /// The failure of a git call that had to succeed.
    fn git_failed(args: &[&str], output: &GitOutput) -> WorktreeError {
        let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        stderr.truncate(stderr.floor_char_boundary(2_000));
        GitError::Failed {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            code: output.code,
            stderr,
        }
        .into()
    }

    /// The epoch binding for now. A machine under load can fail to give
    /// a steady reading of its clocks for a moment; a few more tries
    /// cost microseconds, a refused create costs the caller a retry.
    fn binding(&self) -> Result<EpochBinding, WorktreeError> {
        let attach = self.state().attach;
        let mut reading = EpochBinding::now(&*self.deps.clock, attach);
        for _ in 1..BINDING_TRIES {
            if reading.is_ok() {
                break;
            }
            reading = EpochBinding::now(&*self.deps.clock, attach);
        }
        reading.map_err(WorktreeError::from)
    }

    /// Whether the epoch a binding was read in still holds: the same
    /// boot, the same attach instance, no backward step of the clock. A
    /// reading that is not steady is taken again; one that never is
    /// counts as a no.
    fn binding_holds(&self, binding: &EpochBinding) -> bool {
        let attach = self.state().attach;
        for _ in 0..BINDING_TRIES {
            match binding.check(&*self.deps.clock, attach) {
                Ok(_) => return true,
                Err(hr_track::judge::EpochEnd::ClockUnsteady) => {}
                Err(_) => return false,
            }
        }
        false
    }

    /// Emit the event of a finished operation.
    fn emit(
        &self,
        op: &str,
        steps: &Steps,
        id: Option<WorktreeId>,
        commit: Option<&Oid>,
        counters: &[(Counter, u64)],
        error: Option<&WorktreeError>,
    ) {
        let mut event = Event::ok(PROCESS, op, self.deps.clock.realtime_ns(), steps.total_ns());
        event.worktree = id.map(|id| id.to_string());
        event.commit = commit.map(ToString::to_string);
        event.steps.clone_from(&steps.steps);
        for (counter, amount) in counters {
            if *amount != 0 {
                event.counters.insert(counter.name().to_owned(), *amount);
            }
        }
        let event = match error {
            Some(error) => event.failed(error),
            None => event,
        };
        self.deps.events.emit(&event);
    }

    /// Add to the agent's counters what one operation counted.
    fn count(&self, counters: &[(Counter, u64)]) {
        for (counter, amount) in counters {
            self.deps.counters.add(*counter, *amount);
        }
    }

    /// Read the attach instance, or draw one and write it.
    fn attach_instance_of_run(&self, drawn: u64) -> Result<(u64, bool), WorktreeError> {
        let path = self.run.attach_instance();
        let stored = std::fs::read_to_string(&path)
            .ok()
            .filter(|text| text.trim_end().len() == 16)
            .and_then(|text| u64::from_str_radix(text.trim_end(), 16).ok());
        if let Some(attach) = stored {
            return Ok((attach, false));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io_error("create", parent))?;
        }
        durable::write_atomic(&path, format!("{drawn:016x}\n").as_bytes(), Durability::None)?;
        Ok((drawn, true))
    }

    /// Scan `wt/*/record`, rebuild the slot table and the name index,
    /// read or draw the attach instance, and make the common dir if the
    /// volume is new. Mounts nothing.
    ///
    /// A slot named by two records goes to the one that is not
    /// `removing`: the other's overlay has left the slot, or its removal
    /// is rolled back by its reap and refused the slot then. Two records
    /// that both claim a slot and are not `removing` is damage: both are
    /// kept, neither is attached, and `hr doctor` reports them.
    pub fn load(&self) -> Result<Loaded, WorktreeError> {
        let config = &self.deps.config;
        let worktrees = self.volume.worktrees();
        for dir in [worktrees.clone(), self.run.holds(), config.node.slot_root.clone()] {
            std::fs::create_dir_all(&dir).map_err(io_error("create", &dir))?;
        }
        // The run directory is searchable by every user, so that the
        // hook and `hr` reach the agent socket. Hold mounts and scratch
        // mounts are the agent's alone: a user who could enter a hold
        // would keep a removed worktree's overlay busy.
        let private = self.run.private("");
        std::fs::create_dir_all(&private).map_err(io_error("create", &private))?;
        for dir in [self.run.holds(), private] {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .map_err(io_error("set the mode of", &dir))?;
        }
        let mut seed = [0u8; 32];
        let urandom = Path::new("/dev/urandom");
        std::fs::File::open(urandom)
            .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut seed))
            .map_err(io_error("read", urandom))?;
        let word = |at: usize| {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&seed[at..at + 8]);
            u64::from_le_bytes(bytes)
        };
        let (attach, new_attach) = self.attach_instance_of_run(word(0) | 1)?;

        // Whether this process can give files to an owner: what a file
        // it makes belongs to.
        let probe = worktrees.join(format!(".owner-probe.{}", std::process::id()));
        std::fs::write(&probe, b"").map_err(io_error("write", &probe))?;
        let owners = {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(&probe).map_err(io_error("stat", &probe))?;
            Owners {
                root: meta.uid() == 0,
                own: (meta.uid(), meta.gid()),
                map: hr_common::IdMap::of_process().clone(),
            }
        };
        remove_file(&probe)?;

        // The repository's owner must exist here: the common dir is
        // given to it and stock git runs as it.
        owners.check((config.repo.owner_uid, config.repo.owner_gid))?;
        let owner = owners.give((config.repo.owner_uid, config.repo.owner_gid));
        gitdir::ensure_common_dir_as(
            &self.volume.common_dir(),
            &config.node_layout().mirror(),
            &config.repo.push_url,
            &*self.deps.git,
            owner,
        )?;

        let mut records = Vec::new();
        let mut unreadable = Vec::new();
        for entry in std::fs::read_dir(&worktrees).map_err(io_error("list", &worktrees))? {
            let entry = entry.map_err(io_error("list", &worktrees))?;
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let id: Option<WorktreeId> =
                entry.file_name().to_str().and_then(|name| name.parse().ok());
            let record = id.and_then(|id| {
                let bytes = std::fs::read(self.volume.record(id)).ok()?;
                Record::decode(&bytes).ok().filter(|record| record.id == id)
            });
            match record {
                Some(record) => records.push(record),
                None => unreadable.push(entry.path()),
            }
        }
        records.sort_by_key(|record| record.id);
        unreadable.sort();

        let mut slots = SlotTable::new();
        let mut conflicts = BTreeSet::new();
        for record in records.iter().filter(|record| record.state != WorktreeState::Removing) {
            if let Some(slot) = record.slot
                && let Err(other) = slots.adopt(slot, record.id)
            {
                conflicts.insert(record.id);
                conflicts.insert(other);
            }
        }
        for record in records.iter().filter(|record| record.state == WorktreeState::Removing) {
            // Its overlay is still at the slot: the removal was not
            // answered, and its reap rolls it back.
            if let Some(slot) = record.slot
                && self.overlay_at_slot(record)?
            {
                let _ = slots.adopt(slot, record.id);
            }
        }

        let reaps = records
            .iter()
            .filter(|record| record.state == WorktreeState::Removing)
            .map(|record| ReapJob { id: record.id })
            .collect();
        let mut state = self.state();
        *state = State {
            loaded: true,
            attach,
            owners,
            slots,
            worktrees: records
                .iter()
                .map(|record| (record.id, Entry { record: record.clone(), claim: None }))
                .collect(),
            conflicts,
            unreadable: unreadable.clone(),
            branches: BTreeSet::new(),
            ids: UlidGenerator::new(u128::from(word(8)) | (u128::from(word(16)) << 64)),
            random: word(24),
        };
        drop(state);
        Ok(Loaded { records, reaps, unreadable, attach, new_attach })
    }

    /// The template environment of this node: asked of stock git once.
    pub fn template_env(&self) -> Result<TemplateEnv, WorktreeError> {
        let cached = self.env.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(env) = cached {
            return Ok(env);
        }
        let common = self.volume.common_dir();
        let content_hash = |path: &Path| {
            std::fs::read(path).map_or(0, |bytes| hr_common::durable::checksum64(&bytes))
        };
        let owner = self.repo_owner();
        let version = self.git(&common, &["version"], owner)?;
        if !version.success() {
            return Err(Self::git_failed(&["version"], &version));
        }
        // Exit code 1: the key is not set.
        let excludes = self.git(&common, &["config", "--get", "core.excludesFile"], owner)?;
        let excludes_file = match String::from_utf8_lossy(&excludes.stdout).trim_end() {
            "" => 0,
            path => content_hash(Path::new(path)),
        };
        let env = TemplateEnv {
            git_version: String::from_utf8_lossy(&version.stdout).trim_end().to_owned(),
            slot_root: self.deps.config.node.slot_root.clone(),
            info_exclude: content_hash(&common.join("info").join("exclude")),
            excludes_file,
            // What `uname` reports as the system name, which git stores.
            uname: match std::env::consts::OS {
                "linux" => "Linux".to_owned(),
                "macos" => "Darwin".to_owned(),
                other => other.to_owned(),
            },
        };
        *self.env.lock().unwrap_or_else(PoisonError::into_inner) = Some(env.clone());
        Ok(env)
    }

    /// Every record, by id.
    pub fn list(&self) -> Result<Vec<Record>, WorktreeError> {
        self.ensure_loaded()?;
        Ok(self.state().worktrees.values().map(|entry| entry.record.clone()).collect())
    }

    /// `wt/` directories without a readable record, as the last load
    /// found them.
    #[must_use]
    pub fn unreadable(&self) -> Vec<PathBuf> {
        self.state().unreadable.clone()
    }

    /// Records whose slot another record names too.
    #[must_use]
    pub fn slot_conflicts(&self) -> Vec<WorktreeId> {
        self.state().conflicts.iter().copied().collect()
    }

    /// Find a record by id, name, or a path at or below its slot or its
    /// symlink.
    pub fn find(&self, reference: &WorktreeRef) -> Result<Record, WorktreeError> {
        self.ensure_loaded()?;
        let records: Vec<Record> =
            self.state().worktrees.values().map(|entry| entry.record.clone()).collect();
        escape::pick(&records, &self.deps.config.node.slot_root, reference)
    }
}
