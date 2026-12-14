//! hr-worktree: worktree lifecycle as a library.
//!
//! A worktree is one kernel overlayfs mount at a slot: lower in snapfs,
//! upper on the volume, a real gitdir beside it (architecture, section
//! 4). This crate makes, mounts, unmounts and removes them. It is a
//! library so that the agent and the no-agent mode of `hr` share one
//! implementation, and so that everything but the mount calls is tested
//! on any OS.
//!
//! - [`record`]: the durable worktree record;
//! - [`slots`]: the slot table, rebuilt from records;
//! - [`gitdir`]: the hand-made linked-worktree admin directory and the
//!   pinned git configuration;
//! - [`template`]: index templates: build, cache, deliver;
//! - [`mount`]: the [`Mounter`] seam, the fixed overlay options, a fake;
//! - [`git`]: the [`GitRunner`] seam to the stock git binary, and a
//!   scripted fake;
//! - [`lifecycle`]: create, remove, fork, attach, detach, and the two
//!   ways out that need no agent, eject and salvage;
//! - [`doctor`]: the checks `hr doctor` runs on worktrees.
//!
//! Git semantics always run stock git: this crate writes a gitdir and a
//! first index once, before a worktree is live, and afterwards never
//! writes HEAD, refs, the index or a tracked file (INV-GIT-OWNS-STATE).
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, section 7.6.

#![warn(missing_docs)]

mod copy;
pub mod doctor;
pub mod git;
pub mod gitdir;
pub mod lifecycle;
pub mod mount;
pub mod record;
pub mod slots;
pub mod template;

pub use error::WorktreeError;
pub use git::GitRunner;
pub use lifecycle::Lifecycle;
pub use mount::{Mounter, OverlaySpec};
pub use record::Record;
pub use slots::SlotTable;

mod error {
    use hr_common::durable::DurableError;
    use hr_common::error::{Classify, ErrorKind};
    use hr_common::{Slot, WorktreeId};

    use crate::git::GitError;
    use crate::mount::MountError;

    /// A failure of a lifecycle operation. Refusals are typed: a harness
    /// matches on [`Classify::code`], never on a message.
    #[derive(Debug, thiserror::Error)]
    pub enum WorktreeError {
        /// No record with this id or name.
        #[error("no worktree {0}")]
        Unknown(String),
        /// A worktree with this name exists.
        #[error("a worktree named {0:?} exists")]
        NameTaken(String),
        /// A name that is not `[A-Za-z0-9._-]{1,64}`.
        #[error("{0:?} is not a worktree name ([A-Za-z0-9._-], 1 to 64 characters)")]
        BadName(String),
        /// Every slot is in use.
        #[error("all {0} slots are in use")]
        NoSlot(u16),
        /// The snapshot directory is not visible: snapfs is down or the
        /// commit was not ensured.
        #[error("snapshot {0} is not mounted")]
        SnapshotAbsent(String),
        /// `--branch` names a branch that another worktree has checked
        /// out, or one that exists and is not at the base.
        #[error("branch {branch:?} cannot be used: {reason}")]
        BranchInUse {
            /// The branch.
            branch: String,
            /// Why.
            reason: String,
        },
        /// The node mirror does not hold the commit yet (Q-GIT-2).
        #[error("the node mirror does not hold commit {0}")]
        HistoryAbsent(String),
        /// The removal guard found uncommitted, untracked or unpushed
        /// work, or could not prove there is none.
        #[error("worktree {id} holds work: {detail}; use --force to remove it anyway")]
        WorkExists {
            /// The worktree.
            id: WorktreeId,
            /// What was found.
            detail: String,
        },
        /// The mount is in use: a process has its working directory or an
        /// open file inside, here or in a pod.
        #[error("worktree {id} at {slot} is in use")]
        Busy {
            /// The worktree.
            id: WorktreeId,
            /// Its slot.
            slot: Slot,
        },
        /// The operation needs the worktree in another state.
        #[error("worktree {id} is {state}, which does not allow this")]
        WrongState {
            /// The worktree.
            id: WorktreeId,
            /// Its state.
            state: hr_common::WorktreeState,
        },
        /// Another lifecycle operation holds the worktree's claim.
        #[error("worktree {id} is busy with {operation}")]
        Claimed {
            /// The worktree.
            id: WorktreeId,
            /// The operation that holds the claim.
            operation: &'static str,
        },
        /// The hold mount of an unfinished removal keeps an overlay of
        /// this upper alive: it cannot be mounted a second time.
        #[error("worktree {0} is still held by an unfinished removal")]
        HoldAlive(WorktreeId),
        /// An overlay of this upper is alive in a mount namespace this
        /// process does not see: a second one over the same upper is
        /// undefined behaviour, so it is not mounted until that one is
        /// gone.
        #[error("an overlay of worktree {0} is still alive in another mount namespace")]
        OverlayAlive(WorktreeId),
        /// A git operation is in progress in the source of a fork.
        #[error("worktree {0} has a git operation in progress")]
        OperationInProgress(WorktreeId),
        /// The slot still carries an overlay of an earlier snapfs session.
        #[error("slot {0} carries an overlay of a dead session; stop its users and unmount it")]
        StaleOverlay(Slot),
        /// The tier cannot do this.
        #[error("the {tier} tier does not support {what}")]
        Tier {
            /// The tier in use.
            tier: hr_common::Tier,
            /// The operation.
            what: &'static str,
        },
        /// The owner does not exist in the user namespace of this
        /// process: in the one-identity namespace of the rootless tier
        /// the only owner is the agent's own.
        #[error(
            "owner {uid}:{gid} does not exist in the user namespace of this node; \
             its worktrees have one owner, the agent's own"
        )]
        OwnerUnmapped {
            /// The uid asked for.
            uid: u32,
            /// The gid asked for.
            gid: u32,
        },
        /// The process a new worktree was made for does not see its
        /// overlay at the slot: it holds a private copy of the mount
        /// table, taken before the worktree was mounted. For it the path
        /// is the bare directory under the mount. The creation was taken
        /// back.
        #[error(
            "the caller (pid {pid}) does not see the mount of the new worktree at {}: it is in \
             a mount namespace this node's new mounts do not reach, so the worktree was not \
             made; run hr where they do (a private copy of the mount table never gets them)",
            .path.display()
        )]
        Unseen {
            /// The caller.
            pid: u32,
            /// The slot the overlay was mounted at.
            path: std::path::PathBuf,
        },
        /// A record, seen set or template is damaged.
        #[error(transparent)]
        Durable(#[from] DurableError),
        /// A mount call failed.
        #[error(transparent)]
        Mount(#[from] MountError),
        /// Stock git failed.
        #[error(transparent)]
        Git(#[from] GitError),
        /// Change tracking failed.
        #[error(transparent)]
        Track(#[from] hr_track::TrackError),
        /// The tree store failed.
        #[error(transparent)]
        Store(#[from] hr_store::StoreError),
        /// The index writer refused the walk.
        #[error("native index: {0}")]
        Index(String),
        /// A file operation failed.
        #[error("{op} {path}: {source}")]
        Io {
            /// What was attempted.
            op: &'static str,
            /// On which path.
            path: String,
            /// The system error.
            source: std::io::Error,
        },
        /// The caller's symlink path holds something that is not a
        /// symlink into the slot root.
        #[error("{} exists and is not a symlink to a worktree", .0.display())]
        LinkTaken(std::path::PathBuf),
        /// The destination of an eject or a salvage exists.
        #[error("{} exists", .0.display())]
        DestinationExists(std::path::PathBuf),
        /// No reading of the clock was steady enough to bind an epoch
        /// or a guard to.
        #[error("the clock cannot be read steadily ({0:?})")]
        Clock(hr_track::judge::EpochEnd),
        /// The body is not written yet. Nothing in this crate returns it
        /// any more; the variant stays while other crates of the
        /// workspace are being written against this enum.
        #[error("{0} is not implemented")]
        NotImplemented(&'static str),
    }

    impl From<hr_track::judge::EpochEnd> for WorktreeError {
        fn from(end: hr_track::judge::EpochEnd) -> WorktreeError {
            WorktreeError::Clock(end)
        }
    }

    impl Classify for WorktreeError {
        fn kind(&self) -> ErrorKind {
            use WorktreeError as E;
            match self {
                E::Unknown(_) | E::SnapshotAbsent(_) | E::HistoryAbsent(_) => ErrorKind::Missing,
                E::BadName(_) => ErrorKind::Invalid,
                E::NameTaken(_)
                | E::NoSlot(_)
                | E::BranchInUse { .. }
                | E::WorkExists { .. }
                | E::Busy { .. }
                | E::WrongState { .. }
                | E::Claimed { .. }
                | E::HoldAlive(_)
                | E::OverlayAlive(_)
                | E::OperationInProgress(_)
                | E::StaleOverlay(_)
                | E::LinkTaken(_)
                | E::DestinationExists(_) => ErrorKind::Refused,
                E::Tier { .. } | E::OwnerUnmapped { .. } | E::Unseen { .. } => {
                    ErrorKind::Unsupported
                }
                E::Durable(error) => error.kind(),
                E::Mount(error) => error.kind(),
                E::Git(error) => error.kind(),
                E::Track(error) => error.kind(),
                E::Store(error) if error.is_missing() => ErrorKind::Missing,
                E::Store(error) if error.is_corrupt() => ErrorKind::Corrupt,
                E::Store(_) | E::Index(_) => ErrorKind::Internal,
                E::Io { .. } | E::Clock(_) => ErrorKind::Unavailable,
                E::NotImplemented(_) => ErrorKind::NotImplemented,
            }
        }

        fn code(&self) -> &'static str {
            use WorktreeError as E;
            match self {
                E::Unknown(_) => "worktree.unknown",
                E::NameTaken(_) => "worktree.name_taken",
                E::BadName(_) => "worktree.bad_name",
                E::NoSlot(_) => "worktree.no_slot",
                E::SnapshotAbsent(_) => "worktree.snapshot_absent",
                E::BranchInUse { .. } => "worktree.branch_in_use",
                E::HistoryAbsent(_) => "worktree.history_absent",
                E::WorkExists { .. } => "worktree.work_exists",
                E::Busy { .. } => "worktree.busy",
                E::WrongState { .. } => "worktree.wrong_state",
                E::Claimed { .. } => "worktree.claimed",
                E::HoldAlive(_) => "worktree.hold_alive",
                E::OverlayAlive(_) => "worktree.overlay_alive",
                E::OperationInProgress(_) => "worktree.operation_in_progress",
                E::StaleOverlay(_) => "worktree.stale_overlay",
                E::Tier { .. } => "worktree.tier",
                E::OwnerUnmapped { .. } => "worktree.owner_unmapped",
                E::Unseen { .. } => "worktree.unseen",
                E::Durable(_) => "worktree.durable",
                E::Mount(_) => "worktree.mount",
                E::Git(_) => "worktree.git",
                E::Track(_) => "worktree.track",
                E::Store(_) => "worktree.store",
                E::Index(_) => "worktree.index",
                E::Io { .. } => "worktree.io",
                E::LinkTaken(_) => "worktree.link_taken",
                E::DestinationExists(_) => "worktree.destination_exists",
                E::Clock(_) => "worktree.clock",
                E::NotImplemented(_) => "worktree.not_implemented",
            }
        }
    }
}
