//! The counter registry.
//!
//! Every counter a budget or the oracle reads is named here, once
//! (R-ENG-OBSERVABLE-BY-DEFAULT). A process keeps one [`Counters`]; hot
//! paths add to it with one relaxed atomic add and no allocation. The
//! agent reports the values of every process through `hr stats --json`,
//! keyed by [`Counter::name`].
//!
//! Counters only grow. A budget is a difference between two readings, so
//! nothing ever resets a counter.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

macro_rules! counters {
    ($( $(#[$doc:meta])* $variant:ident => $name:literal, )+) => {
        /// One named counter.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[repr(u16)]
        pub enum Counter {
            $( $(#[$doc])* $variant, )+
        }

        impl Counter {
            /// Every counter, in registry order.
            pub const ALL: &'static [Counter] = &[ $( Counter::$variant, )+ ];

            /// The stable dotted name used in events, `hr stats` and
            /// `budgets.toml`.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $( Counter::$variant => $name, )+
                }
            }
        }
    };
}

counters! {
    // snapfs: one counter per FUSE opcode the kernel sends.
    /// LOOKUP requests, positive and negative.
    SnapfsLookup => "snapfs.req.lookup",
    /// LOOKUP requests answered with a negative entry.
    SnapfsLookupNegative => "snapfs.req.lookup_negative",
    /// GETATTR requests.
    SnapfsGetattr => "snapfs.req.getattr",
    /// READLINK requests.
    SnapfsReadlink => "snapfs.req.readlink",
    /// READ requests.
    SnapfsRead => "snapfs.req.read",
    /// READDIR requests.
    SnapfsReaddir => "snapfs.req.readdir",
    /// READDIRPLUS requests.
    SnapfsReaddirplus => "snapfs.req.readdirplus",
    /// OPEN requests. One per session at most: the first is answered
    /// `ENOSYS` and the kernel stops sending them.
    SnapfsOpen => "snapfs.req.open",
    /// OPENDIR requests. One per session at most, as for OPEN.
    SnapfsOpendir => "snapfs.req.opendir",
    /// RELEASE and RELEASEDIR requests. Zero with zero-message opens.
    SnapfsRelease => "snapfs.req.release",
    /// STATFS requests: one per overlay mount.
    SnapfsStatfs => "snapfs.req.statfs",
    /// IOCTL requests: one per copy-up.
    SnapfsIoctl => "snapfs.req.ioctl",
    /// GETXATTR and LISTXATTR requests.
    SnapfsXattr => "snapfs.req.xattr",
    /// ACCESS requests.
    SnapfsAccess => "snapfs.req.access",
    /// Any other opcode that expects a reply.
    SnapfsOther => "snapfs.req.other",
    /// FORGET and BATCH_FORGET messages. They expect no reply and are not
    /// round trips.
    SnapfsForget => "snapfs.msg.forget",
    /// INTERRUPT messages. No reply, not a round trip.
    SnapfsInterrupt => "snapfs.msg.interrupt",
    /// Content bytes returned by READ.
    SnapfsReadBytes => "snapfs.read.bytes",
    /// Directory entries returned by READDIR and READDIRPLUS.
    SnapfsDirEntries => "snapfs.readdir.entries",
    /// Requests answered with `EIO`.
    SnapfsEio => "snapfs.reply.eio",
    /// READ requests that parked on a missing blob.
    SnapfsMissParked => "snapfs.miss.parked",
    /// Parked READ requests that failed at the bound.
    SnapfsMissTimeouts => "snapfs.miss.timeouts",
    /// Node ids issued.
    SnapfsNodesIssued => "snapfs.nodes.issued",
    /// Node ids that were replaced because of a hash collision.
    SnapfsNodesReplaced => "snapfs.nodes.replaced",
    /// Nodes the kernel forgot.
    SnapfsNodesForgotten => "snapfs.nodes.forgotten",
    /// Node table slots of forgotten nodes that were issued again.
    SnapfsNodesReused => "snapfs.nodes.reused",
    /// Parked READ requests left unanswered at a drain, for the kernel to
    /// send again to the next snapfs.
    SnapfsMissAbandoned => "snapfs.miss.abandoned",
    /// Parked READ requests ended with `EINTR` by an INTERRUPT.
    SnapfsMissInterrupted => "snapfs.miss.interrupted",
    /// Replies the kernel refused because their request was no longer in
    /// flight on the descriptor they were written to: it was interrupted,
    /// or sent again after a resend notification.
    SnapfsReplyNotInFlight => "snapfs.reply.not_in_flight",

    // The holder.
    /// `FUSE_NOTIFY_RESEND` notifications written.
    HolderResends => "holder.resends",
    /// Requests the holder parked while no snapfs was attached.
    HolderParked => "holder.parked",
    /// Parked requests the holder failed with `EIO` at the bound.
    HolderExpired => "holder.expired",
    /// Requests the holder answered itself (IOCTL, STATFS).
    HolderAnswered => "holder.answered",
    /// FORGET messages the holder kept and handed to the next snapfs.
    HolderForgets => "holder.forgets",
    /// Handovers to a snapfs.
    HolderHandovers => "holder.handovers",

    // The fetch client.
    /// Network requests in the sense of the budgets: one batch message on
    /// a `GetBlobs` stream, or one call of any other kind.
    FetchRequests => "fetch.requests",
    /// Batch messages sent on `GetBlobs` streams.
    FetchBlobBatches => "fetch.blob.batches",
    /// Blobs received and stored.
    FetchBlobs => "fetch.blob.count",
    /// Frame bytes received for blobs.
    FetchBlobWireBytes => "fetch.blob.wire_bytes",
    /// Content bytes of the blobs received.
    FetchBlobContentBytes => "fetch.blob.content_bytes",
    /// `GetTrees` calls.
    FetchTreeCalls => "fetch.tree.calls",
    /// Tree records received and stored.
    FetchTrees => "fetch.tree.count",
    /// Record bytes received for trees.
    FetchTreeWireBytes => "fetch.tree.wire_bytes",
    /// `GetSegments` calls.
    FetchSegmentCalls => "fetch.segment.calls",
    /// Segment bytes received.
    FetchSegmentWireBytes => "fetch.segment.wire_bytes",
    /// `ResolveRef` calls.
    FetchResolveCalls => "fetch.resolve.calls",
    /// `Lease` calls.
    FetchLeaseCalls => "fetch.lease.calls",
    /// Commits moved from miss batches to a bulk segment stream.
    FetchBulkSwitches => "fetch.bulk_switches",
    /// Objects refused because they did not match their content address.
    FetchVerifyFailures => "fetch.verify_failures",
    /// Calls that failed for any reason.
    FetchFailures => "fetch.failures",
    /// Waiters that failed at the bound.
    FetchWaitTimeouts => "fetch.wait.timeouts",

    // Worktree lifecycle, counted by the agent.
    /// Worktrees created.
    CreateCount => "create.count",
    /// Creations that failed.
    CreateFailed => "create.failed",
    /// Network requests made on behalf of creations.
    CreateNetRequests => "create.net_requests",
    /// Creations that found their index template.
    CreateTemplateHits => "create.template.hits",
    /// Creations that wrote a native index because no template existed.
    CreateTemplateMisses => "create.template.misses",
    /// Index bytes copied by creations.
    CreateIndexBytes => "create.index.bytes",
    /// Creations that waited for a clock tick because the cookie's change
    /// time did not lead the upper root's (a coarse file system clock).
    CreateStampWaits => "create.stamp_waits",
    /// Removals answered.
    RemoveCount => "remove.count",
    /// Removals refused by the guard or by a busy mount.
    RemoveRefused => "remove.refused",
    /// Removals that parked the worktree because work arrived late.
    RemoveParked => "remove.parked",
    /// Forced removals that condemned a busy worktree.
    RemoveCondemned => "remove.condemned",
    /// Worktrees mounted by attach.
    AttachCount => "attach.count",
    /// Records attach refused to mount.
    AttachRefused => "attach.refused",
    /// Worktrees forked.
    ForkCount => "fork.count",
    /// Index templates baked.
    TemplateBakes => "template.bakes",
    /// Template bakes that failed.
    TemplateBakeFailures => "template.bake.failures",
    /// Commits pre-warmed.
    PrewarmCount => "prewarm.count",

    // The hook, counted by the agent.
    /// Hook queries received.
    HookQueries => "hook.queries",
    /// Answers with no path.
    HookAnswersEmpty => "hook.answers.empty",
    /// Answers that named paths.
    HookAnswersPaths => "hook.answers.paths",
    /// Answers that were `/` alone.
    HookAnswersSlash => "hook.answers.slash",
    /// Bytes of all answers.
    HookAnswerBytes => "hook.answer.bytes",
    /// Paths and prefixes in all answers.
    HookAnswerPaths => "hook.answer.path_count",
    /// Upper entries visited by walks.
    HookWalkEntries => "hook.walk.entries",
    /// Paths appended to seen sets.
    HookSeenAppended => "hook.seen.appended",
    /// `git check-ignore` runs for unvouched roots: one per answer that
    /// met a root without a verdict, whatever the number of roots.
    HookIgnoreChecks => "hook.ignore_checks",
    /// Queries that failed, after which git scans without the hook.
    HookErrors => "hook.errors",

    // Every process.
    /// Events dropped because the event writer's queue was full.
    EventsDropped => "events.dropped",
    /// Control requests refused because the slow lane and its queue were
    /// full.
    AgentOverloaded => "agent.overloaded",

    // The server.
    /// Commits ingested.
    ServerIngestCommits => "server.ingest.commits",
    /// Tree records written by ingest.
    ServerIngestTrees => "server.ingest.trees",
    /// Blobs written by ingest.
    ServerIngestBlobs => "server.ingest.blobs",
    /// Upstream fetches run.
    ServerMirrorFetches => "server.mirror.fetches",
    /// Ref events published.
    ServerRefEvents => "server.ref_events",
    /// `ResolveRef` calls served.
    ServerResolveCalls => "server.rpc.resolve",
    /// `GetTrees` calls served.
    ServerTreeCalls => "server.rpc.trees",
    /// `GetBlobs` batch messages served.
    ServerBlobBatches => "server.rpc.blob_batches",
    /// `GetSegments` calls served.
    ServerSegmentCalls => "server.rpc.segments",
    /// `Lease` calls served.
    ServerLeaseCalls => "server.rpc.lease",
}

impl Counter {
    /// The snapfs opcodes that are round trips: the kernel waits for a
    /// reply. `snapfs.roundtrips`, the sum over these, is what the
    /// round-trip budgets (B-WARM-DAEMON-ROUNDTRIPS and its relatives)
    /// read.
    pub const SNAPFS_ROUNDTRIPS: &'static [Counter] = &[
        Counter::SnapfsLookup,
        Counter::SnapfsGetattr,
        Counter::SnapfsReadlink,
        Counter::SnapfsRead,
        Counter::SnapfsReaddir,
        Counter::SnapfsReaddirplus,
        Counter::SnapfsOpen,
        Counter::SnapfsOpendir,
        Counter::SnapfsRelease,
        Counter::SnapfsStatfs,
        Counter::SnapfsIoctl,
        Counter::SnapfsXattr,
        Counter::SnapfsAccess,
        Counter::SnapfsOther,
    ];

    /// The name of the derived sum over [`Counter::SNAPFS_ROUNDTRIPS`].
    pub const SNAPFS_ROUNDTRIPS_NAME: &'static str = "snapfs.roundtrips";

    /// The counter with this name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Counter> {
        Counter::ALL.iter().copied().find(|counter| counter.name() == name)
    }
}

impl fmt::Display for Counter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The counters of one process.
pub struct Counters {
    values: Vec<AtomicU64>,
}

impl Counters {
    /// All counters at zero.
    #[must_use]
    pub fn new() -> Counters {
        Counters { values: Counter::ALL.iter().map(|_| AtomicU64::new(0)).collect() }
    }

    /// Add to a counter. Lock-free, no allocation.
    #[inline]
    pub fn add(&self, counter: Counter, amount: u64) {
        self.values[counter as usize].fetch_add(amount, Ordering::Relaxed);
    }

    /// Add one to a counter.
    #[inline]
    pub fn inc(&self, counter: Counter) {
        self.add(counter, 1);
    }

    /// The current value of a counter.
    #[must_use]
    pub fn get(&self, counter: Counter) -> u64 {
        self.values[counter as usize].load(Ordering::Relaxed)
    }

    /// The sum over [`Counter::SNAPFS_ROUNDTRIPS`].
    #[must_use]
    pub fn snapfs_roundtrips(&self) -> u64 {
        Counter::SNAPFS_ROUNDTRIPS.iter().map(|counter| self.get(*counter)).sum()
    }

    /// Every counter with its value, in registry order, zeros included: a
    /// reader must be able to tell a zero from a missing counter.
    #[must_use]
    pub fn snapshot(&self) -> Vec<(Counter, u64)> {
        Counter::ALL.iter().map(|counter| (*counter, self.get(*counter))).collect()
    }
}

impl Default for Counters {
    fn default() -> Counters {
        Counters::new()
    }
}

impl fmt::Debug for Counters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let nonzero = self.snapshot().into_iter().filter(|(_, value)| *value != 0);
        f.debug_map().entries(nonzero.map(|(counter, value)| (counter.name(), value))).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_dotted_and_resolvable() {
        let mut names: Vec<&str> = Counter::ALL.iter().map(|counter| counter.name()).collect();
        for (index, counter) in Counter::ALL.iter().enumerate() {
            assert_eq!(*counter as usize, index);
            assert_eq!(Counter::from_name(counter.name()), Some(*counter));
            let name = counter.name();
            assert!(name.contains('.'), "{name}");
            assert!(
                name.bytes().all(|b| b.is_ascii_lowercase() || b == b'.' || b == b'_'),
                "{name}"
            );
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Counter::ALL.len());
        assert_eq!(Counter::from_name(Counter::SNAPFS_ROUNDTRIPS_NAME), None);
    }

    #[test]
    fn roundtrips_exclude_messages_without_a_reply() {
        let counters = Counters::new();
        counters.inc(Counter::SnapfsLookup);
        counters.add(Counter::SnapfsRead, 2);
        counters.add(Counter::SnapfsForget, 10);
        counters.add(Counter::SnapfsLookupNegative, 1);
        assert_eq!(counters.snapfs_roundtrips(), 3);
        assert_eq!(counters.snapshot().len(), Counter::ALL.len());
        assert_eq!(counters.get(Counter::SnapfsForget), 10);
    }
}
