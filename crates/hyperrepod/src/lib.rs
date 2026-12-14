//! hyperrepod: the node agent.
//!
//! The agent is the only process that mounts worktrees and the only one
//! git's hook talks to. It keeps no state that it cannot rebuild from
//! records on the volume, the node store and the mount table: restart,
//! upgrade and crash recovery are one code path
//! (R-ENG-STATE-IS-REBUILDABLE).
//!
//! - [`agent`]: [`Agent`]: start, the request dispatcher, the hook
//!   answer;
//! - [`socket`]: the control socket: accept, peer credentials, framing,
//!   the lanes;
//! - [`probe`]: tier probing by trial, and its scripted fake;
//! - [`snapfs`]: the seam to snapfs, its socket client and its fake;
//! - [`clock`]: the system clock;
//! - [`refs`]: the ref watch and the pinned-ref policy, in two stages;
//! - [`mirror`]: upkeep of the node mirror by stock git;
//! - [`bake`]: index template baking;
//! - [`prewarm`]: the walk that fills the kernel caches for a commit;
//! - [`reaper`]: background work: reaps, bakes, leases, collection.
//!
//! The background modules start no thread themselves: the binary starts
//! one for each of `refs::watch`, `refs::warm`, `mirror::run`,
//! `reaper::reap_worker` and `reaper::work`.
//!
//! The agent links no FUSE code and no tonic of its own: the network
//! client is behind `hr_fetch::Upstream`, and snapfs is another process
//! behind a socket.
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, sections 7.7
//! and 10 to 12.

// `unsafe` is denied by the workspace lints; the module `sys` alone
// opts out, for the two system calls std does not have.
#![warn(missing_docs)]

pub mod agent;
pub mod bake;
pub mod clock;
pub mod mirror;
pub mod prewarm;
pub mod probe;
pub mod reaper;
pub mod refs;
pub mod snapfs;
pub mod socket;
mod sys;

pub use agent::Agent;
pub use error::AgentError;

mod error {
    use hr_api::ClientError;
    use hr_common::error::{Classify, ErrorKind};
    use hr_fetch::UpstreamError;
    use hr_track::TrackError;
    use hr_worktree::WorktreeError;

    /// A failure of an agent operation. Each maps to an `Error` frame on
    /// the control socket and to an event.
    #[derive(Debug, thiserror::Error)]
    pub enum AgentError {
        /// A lifecycle operation failed or was refused.
        #[error(transparent)]
        Worktree(#[from] WorktreeError),
        /// Change tracking failed: the hook exits non-zero.
        #[error(transparent)]
        Track(#[from] TrackError),
        /// snapfs did not answer or refused.
        #[error("snapfs: {0}")]
        Snapfs(#[from] ClientError),
        /// The server did not answer or refused.
        #[error(transparent)]
        Server(#[from] UpstreamError),
        /// A base that is neither a known ref nor a full commit id, or a
        /// commit the server does not know.
        #[error("cannot resolve {0:?} to a commit")]
        UnknownBase(String),
        /// The server refuses the commit for lazy mounting.
        #[error("commit {commit} cannot be mounted lazily: {reason}")]
        CommitRefused {
            /// The commit.
            commit: String,
            /// The server's reason.
            reason: String,
        },
        /// The request is not allowed for the caller's credentials.
        #[error("uid {uid} may not {what}")]
        NotPermitted {
            /// The caller.
            uid: u32,
            /// What was asked.
            what: &'static str,
        },
        /// The caller does not see the mounts of this node, so a
        /// worktree's path would not be the worktree for it: in the
        /// rootless tier, a process outside the namespace of the agent.
        #[error(
            "the caller (pid {pid}) does not see the mounts of this node: in the rootless tier \
             a worktree is mounted only inside the namespace the agent runs in; run hr inside it"
        )]
        CallerOutside {
            /// The caller.
            pid: u32,
        },
        /// Another agent holds the node state lock.
        #[error("another hyperrepod holds {0}")]
        AlreadyRunning(String),
        /// The tier probe found no tier this node supports, or only one
        /// below the tier of the worktrees on the volume. `hr doctor`
        /// names the step.
        #[error("this node cannot make worktrees: no tier is supported (see hr doctor)")]
        NoTier,
        /// The tier probe could not finish: snapfs did not answer. The
        /// agent probes again by itself.
        #[error("this node is not ready to make worktrees yet: snapfs is not serving")]
        TierUnavailable,
        /// The slow lane and its queue are full.
        #[error("the agent is busy with {running} slow requests and {queued} waiting")]
        Overloaded {
            /// Slow requests running.
            running: usize,
            /// Slow requests waiting.
            queued: usize,
        },
        /// The server knows the commit and has not ingested it within the
        /// bound of the call.
        #[error("commit {0} is not ingested yet; try again")]
        CommitPending(String),
        /// The server and snapfs name different root trees for one
        /// commit: nothing is mounted from it.
        #[error("commit {commit} has root tree {server} on the server and {snapfs} in snapfs")]
        RootMismatch {
            /// The commit.
            commit: String,
            /// The root tree `ResolveRef` named.
            server: String,
            /// The root tree `EnsureSnapshot` named.
            snapfs: String,
        },
        /// The request is wrong: a malformed id, a relative path, a hook
        /// protocol version this release does not speak.
        #[error("{0}")]
        Invalid(String),
        /// The tree store could not be read.
        #[error(transparent)]
        Store(#[from] hr_store::StoreError),
        /// The agent is stopping and takes no new request.
        #[error("the agent is shutting down")]
        ShuttingDown,
        /// The volume was detached: the background work mounts nothing
        /// there until a create, an attach or a restart uses it again.
        #[error("the volume is detached")]
        Detached,
        /// This platform cannot run the agent.
        #[error("unsupported platform: {0}")]
        Platform(&'static str),
        /// A file or socket operation failed.
        #[error("{op} {path}: {source}")]
        Io {
            /// What was attempted.
            op: &'static str,
            /// On which path.
            path: String,
            /// The system error.
            source: std::io::Error,
        },
        /// Stock git could not fetch, repack or make the node mirror, or
        /// the mirror has no URL to fetch from.
        #[error("cannot {what} the node mirror: {detail}")]
        Mirror {
            /// What was attempted: `fetch`, `repack`, `init`.
            what: &'static str,
            /// Git's stderr, or the reason.
            detail: String,
        },
        /// The node mirror does not hold a commit and no fetch within
        /// the bound brought it: a worktree there would have no history.
        #[error("the node mirror does not hold commit {commit} yet{}", if detail.is_empty() { String::new() } else { format!(": {detail}") })]
        HistoryAbsent {
            /// The commit.
            commit: String,
            /// Why a fetch of the commit by id failed, when it did.
            detail: String,
        },
        /// A template bake failed: the status of a new worktree was not
        /// empty, or git wrote an index a template cannot be made of.
        #[error("the index template of commit {commit} could not be baked: {reason}")]
        Bake {
            /// The commit.
            commit: String,
            /// What went wrong.
            reason: String,
        },
        /// The body is not written yet.
        #[error("{0} is not implemented")]
        NotImplemented(&'static str),
    }

    impl Classify for AgentError {
        fn kind(&self) -> ErrorKind {
            match self {
                AgentError::Worktree(error) => error.kind(),
                AgentError::Track(error) => error.kind(),
                AgentError::Snapfs(error) => error.kind(),
                AgentError::Server(error) => error.kind(),
                AgentError::UnknownBase(_) => ErrorKind::Missing,
                AgentError::CommitRefused { .. }
                | AgentError::NotPermitted { .. }
                | AgentError::AlreadyRunning(_) => ErrorKind::Refused,
                AgentError::NoTier | AgentError::Platform(_) | AgentError::CallerOutside { .. } => {
                    ErrorKind::Unsupported
                }
                AgentError::TierUnavailable
                | AgentError::Overloaded { .. }
                | AgentError::CommitPending(_)
                | AgentError::ShuttingDown
                | AgentError::Detached
                | AgentError::Mirror { .. }
                | AgentError::HistoryAbsent { .. }
                | AgentError::Io { .. } => ErrorKind::Unavailable,
                AgentError::RootMismatch { .. } => ErrorKind::Corrupt,
                AgentError::Invalid(_) => ErrorKind::Invalid,
                AgentError::Store(error) if error.is_missing() => ErrorKind::Missing,
                AgentError::Store(error) if error.is_corrupt() => ErrorKind::Corrupt,
                AgentError::Bake { .. } | AgentError::Store(_) => ErrorKind::Internal,
                AgentError::NotImplemented(_) => ErrorKind::NotImplemented,
            }
        }

        fn code(&self) -> &'static str {
            match self {
                AgentError::Worktree(error) => error.code(),
                AgentError::Track(error) => error.code(),
                AgentError::Snapfs(_) => "agent.snapfs",
                AgentError::Server(error) => error.code(),
                AgentError::UnknownBase(_) => "agent.unknown_base",
                AgentError::CommitRefused { .. } => "agent.commit_refused",
                AgentError::NotPermitted { .. } => "agent.not_permitted",
                AgentError::CallerOutside { .. } => "agent.caller_outside",
                AgentError::AlreadyRunning(_) => "agent.already_running",
                AgentError::NoTier => "agent.no_tier",
                AgentError::TierUnavailable => "agent.tier_unavailable",
                AgentError::Overloaded { .. } => "agent.overloaded",
                AgentError::CommitPending(_) => "agent.commit_pending",
                AgentError::RootMismatch { .. } => "agent.root_mismatch",
                AgentError::Invalid(_) => "agent.invalid",
                AgentError::Store(_) => "agent.store",
                AgentError::ShuttingDown => "agent.shutting_down",
                AgentError::Detached => "agent.detached",
                AgentError::Platform(_) => "agent.platform",
                AgentError::Io { .. } => "agent.io",
                AgentError::Mirror { .. } => "agent.mirror",
                AgentError::HistoryAbsent { .. } => "agent.history_absent",
                AgentError::Bake { .. } => "agent.bake_failed",
                AgentError::NotImplemented(_) => "agent.not_implemented",
            }
        }
    }
}
