//! The snapfs socket: what the agent asks of the snapfs daemon.
//!
//! snapfs is the only writer of the node store, so everything that puts
//! data on the node goes through it. The frames and the calling
//! convention are those of the agent socket ([`crate::control::call`]).
//!
//! ## Pins
//!
//! A commit is live on a node when a pinned ref or a worktree record
//! names it (architecture, section 8.4). Between the moment the agent
//! decides to use a commit and the moment a record or the ref map names
//! it, nothing does. That window is closed here, in the one process that
//! drops data: every [`SnapfsReply::Snapshot`] carries a pin, and
//! collection treats as live every pin that was held at any time while
//! it ran. The agent releases the pin ([`SnapfsRequest::Unpin`]) once
//! the commit is live by its own records, or its create failed; a pin
//! the agent never releases runs out after `snapfs.pin_ttl_ms`.
//!
//! The rule that makes this complete: a commit becomes live on a node
//! only through `EnsureSnapshot`. The agent's shortcut for a create (no
//! snapfs call) applies only to commits that are live already.

use hr_common::View;
use hr_core::Oid;
use serde::{Deserialize, Serialize};

use crate::text;

/// A request to snapfs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SnapfsRequest {
    /// Versions and session state. Reply: [`SnapfsReply::Hello`].
    Hello,
    /// Make a snapshot mountable and pin it: fetch the tree closure delta
    /// if any tree is absent, verify it, mark the root complete and serve
    /// `<view>/<commit>`. Returns when the directory is visible or the
    /// bound has passed. For a commit that is complete already this is
    /// one local round trip and no network request.
    /// Reply: [`SnapfsReply::Snapshot`].
    EnsureSnapshot(EnsureSnapshot),
    /// Release a pin. Unknown and expired pins are not an error.
    /// Reply: [`SnapfsReply::Done`].
    Unpin {
        /// The pin of a [`SnapfsReply::Snapshot`].
        pin: u64,
    },
    /// Make every blob of a commit present, by bulk segment streams.
    /// Reply: [`SnapfsReply::Prefetched`].
    PrefetchBlobs {
        /// The commit.
        #[serde(with = "text")]
        commit: Oid,
    },
    /// Collect the store by liveness (section 8.4): drop what no live
    /// commit reaches, after invalidating dropped commit directories in
    /// the kernel. Live is: `live`, every pin held at any time since this
    /// request arrived, and the have roots of every closure delta that is
    /// running; the set is read again before each drop.
    /// Reply: [`SnapfsReply::Collected`].
    Collect {
        /// Every commit the agent's records and pinned refs name.
        live: Vec<LiveCommit>,
    },
    /// Every counter of snapfs and, through it, of the holder.
    /// Reply: [`SnapfsReply::Stats`].
    Stats,
    /// A planned restart: refuse further control calls, leave every
    /// parked READ unanswered, tell the holder and exit; the kernel sends
    /// the unanswered requests again to the next snapfs. No reader gets
    /// an error. Reply: [`SnapfsReply::Done`], sent before the exit.
    Drain,
}

/// See [`SnapfsRequest::EnsureSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureSnapshot {
    /// The view to serve it in.
    #[serde(with = "text")]
    pub view: View,
    /// The commit.
    #[serde(with = "text")]
    pub commit: Oid,
    /// The commit's root tree when the caller knows it. Saves a
    /// `ResolveRef` call.
    #[serde(with = "text::option", default)]
    pub root_tree: Option<Oid>,
    /// Bound on the whole call, in milliseconds.
    pub timeout_ms: u64,
}

/// The largest pin id. Ids are JSON numbers, and a JSON reader that
/// keeps numbers in a double must not lose one. The bound is the
/// writer's to keep (snapfs wraps its counter at it); a reader does not
/// check it.
pub const MAX_PIN: u64 = (1 << 53) - 1;

/// One live commit (section 8.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveCommit {
    /// The commit.
    #[serde(with = "text")]
    pub commit: Oid,
    /// True for the current commit of a pinned ref: every blob is kept.
    /// False for the base of a worktree record: present blobs are kept.
    pub pinned: bool,
}

/// A reply from snapfs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum SnapfsReply {
    /// To [`SnapfsRequest::Hello`].
    Hello {
        /// `hr_api::control::CONTROL_API_VERSION` of snapfs.
        api_version: u32,
        /// The session generation: changes when the holder makes a new
        /// FUSE session. Overlays of an older generation are dead.
        session: u64,
        /// The store format version on disk.
        store_format: u32,
        /// The FUSE protocol minor version the kernel negotiated.
        #[serde(default)]
        fuse_minor: u32,
        /// The INIT flags in effect, as the kernel's bit set: the tier
        /// probe checks zero-message opens and the resend notification
        /// here.
        #[serde(default)]
        fuse_flags: u64,
    },
    /// To [`SnapfsRequest::EnsureSnapshot`].
    Snapshot {
        /// The commit's root tree.
        #[serde(with = "text")]
        root_tree: Oid,
        /// Network requests this call made: 0 when the trees were on the
        /// node, at most 2 otherwise (one resolve, one closure delta).
        net_requests: u64,
        /// Tree records fetched.
        trees_fetched: u64,
        /// The pin that keeps the commit live until [`SnapfsRequest::Unpin`]
        /// or the pin's time to live. At most [`MAX_PIN`].
        pin: u64,
    },
    /// To [`SnapfsRequest::PrefetchBlobs`].
    Prefetched {
        /// Network requests made.
        net_requests: u64,
        /// Blobs fetched.
        blobs_fetched: u64,
        /// Frame bytes received.
        wire_bytes: u64,
    },
    /// To [`SnapfsRequest::Collect`].
    Collected {
        /// Store bytes before.
        bytes_before: u64,
        /// Store bytes after.
        bytes_after: u64,
        /// Commit directories invalidated in the kernel.
        commits_dropped: u64,
    },
    /// To [`SnapfsRequest::Stats`].
    Stats {
        /// snapfs, then the holder.
        processes: Vec<crate::control::ProcessCounters>,
        /// `store.bytes`, `store.trees`, `store.blobs`, `snapfs.nodes`
        /// (live), `snapfs.nodes.dead`, `snapfs.nodes.table_bytes`,
        /// `snapfs.nodes.reserve_bytes`, `snapfs.pins`.
        gauges: std::collections::BTreeMap<String, u64>,
    },
    /// To requests with nothing to report.
    Done,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pinned::pinned;

    #[test]
    fn messages_round_trip() {
        let request = SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
            view: View { contract: 1, uid: 1000, gid: 1000 },
            commit: "deadbeef00000000000000000000000000000000".parse().unwrap(),
            root_tree: None,
            timeout_ms: 10_000,
        });
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.starts_with(r#"{"op":"ensure_snapshot","view":"v1-1000-1000""#), "{json}");
        assert_eq!(serde_json::from_str::<SnapfsRequest>(&json).unwrap(), request);
        let reply = SnapfsReply::Hello {
            api_version: 1,
            session: 3,
            store_format: 1,
            fuse_minor: 44,
            fuse_flags: 1 << 39,
        };
        let json = serde_json::to_string(&reply).unwrap();
        assert_eq!(serde_json::from_str::<SnapfsReply>(&json).unwrap(), reply);
        // A reply from an older snapfs lacks the new fields.
        let old = r#"{"reply":"hello","api_version":1,"session":3,"store_format":1}"#;
        assert!(matches!(
            serde_json::from_str::<SnapfsReply>(old).unwrap(),
            SnapfsReply::Hello { fuse_flags: 0, .. }
        ));
        let unpin = serde_json::to_string(&SnapfsRequest::Unpin { pin: MAX_PIN }).unwrap();
        assert_eq!(unpin, r#"{"op":"unpin","pin":9007199254740991}"#);
    }

    /// The position of a request's variant. No wildcard: a new variant
    /// does not compile until it has a place here, and the test below
    /// then fails until it has a pinned text.
    fn request_variant(request: &SnapfsRequest) -> usize {
        match request {
            SnapfsRequest::Hello => 0,
            SnapfsRequest::EnsureSnapshot(_) => 1,
            SnapfsRequest::Unpin { .. } => 2,
            SnapfsRequest::PrefetchBlobs { .. } => 3,
            SnapfsRequest::Collect { .. } => 4,
            SnapfsRequest::Stats => 5,
            SnapfsRequest::Drain => 6,
        }
    }

    /// The same for replies.
    fn reply_variant(reply: &SnapfsReply) -> usize {
        match reply {
            SnapfsReply::Hello { .. } => 0,
            SnapfsReply::Snapshot { .. } => 1,
            SnapfsReply::Prefetched { .. } => 2,
            SnapfsReply::Collected { .. } => 3,
            SnapfsReply::Stats { .. } => 4,
            SnapfsReply::Done => 5,
        }
    }

    #[test]
    fn every_message_has_a_pinned_json_text() {
        let commit: Oid = "deadbeef00000000000000000000000000000000".parse().unwrap();
        let tree: Oid = "4b825dc642cb6eb9a060e54bf8d69288fbee4904".parse().unwrap();
        let view = View { contract: 1, uid: 1000, gid: 1000 };
        let requests: Vec<(SnapfsRequest, &str)> = vec![
            (SnapfsRequest::Hello, r#"{"op":"hello"}"#),
            (
                SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
                    view,
                    commit,
                    root_tree: Some(tree),
                    timeout_ms: 10_000,
                }),
                r#"{"op":"ensure_snapshot","view":"v1-1000-1000","commit":"deadbeef00000000000000000000000000000000","root_tree":"4b825dc642cb6eb9a060e54bf8d69288fbee4904","timeout_ms":10000}"#,
            ),
            (SnapfsRequest::Unpin { pin: MAX_PIN }, r#"{"op":"unpin","pin":9007199254740991}"#),
            (
                SnapfsRequest::PrefetchBlobs { commit },
                r#"{"op":"prefetch_blobs","commit":"deadbeef00000000000000000000000000000000"}"#,
            ),
            (
                SnapfsRequest::Collect { live: vec![LiveCommit { commit, pinned: true }] },
                r#"{"op":"collect","live":[{"commit":"deadbeef00000000000000000000000000000000","pinned":true}]}"#,
            ),
            (SnapfsRequest::Stats, r#"{"op":"stats"}"#),
            (SnapfsRequest::Drain, r#"{"op":"drain"}"#),
        ];
        let mut seen = [false; 7];
        for (request, text) in &requests {
            // Every object of a request is a struct: a field no build
            // knows goes into each, the live commits included.
            pinned(request, text, &[]);
            seen[request_variant(request)] = true;
        }
        assert_eq!(seen, [true; 7], "a request variant has no pinned text");

        let replies: Vec<(SnapfsReply, &str)> = vec![
            (
                SnapfsReply::Hello {
                    api_version: 1,
                    session: 3,
                    store_format: 1,
                    fuse_minor: 44,
                    fuse_flags: 1 << 39,
                },
                r#"{"reply":"hello","api_version":1,"session":3,"store_format":1,"fuse_minor":44,"fuse_flags":549755813888}"#,
            ),
            (
                SnapfsReply::Snapshot {
                    root_tree: tree,
                    net_requests: 2,
                    trees_fetched: 9,
                    pin: 7,
                },
                r#"{"reply":"snapshot","root_tree":"4b825dc642cb6eb9a060e54bf8d69288fbee4904","net_requests":2,"trees_fetched":9,"pin":7}"#,
            ),
            (
                SnapfsReply::Prefetched { net_requests: 1, blobs_fetched: 4, wire_bytes: 4096 },
                r#"{"reply":"prefetched","net_requests":1,"blobs_fetched":4,"wire_bytes":4096}"#,
            ),
            (
                SnapfsReply::Collected { bytes_before: 10, bytes_after: 4, commits_dropped: 1 },
                r#"{"reply":"collected","bytes_before":10,"bytes_after":4,"commits_dropped":1}"#,
            ),
            (
                SnapfsReply::Stats {
                    processes: vec![crate::control::ProcessCounters {
                        process: "snapfs".into(),
                        up: true,
                        counters: std::collections::BTreeMap::new(),
                    }],
                    gauges: [("snapfs.pins".to_owned(), 1)].into(),
                },
                r#"{"reply":"stats","processes":[{"process":"snapfs","up":true,"counters":{}}],"gauges":{"snapfs.pins":1}}"#,
            ),
            (SnapfsReply::Done, r#"{"reply":"done"}"#),
        ];
        let mut seen = [false; 6];
        for (reply, text) in &replies {
            // The two maps of a stats reply take no unknown field.
            pinned(reply, text, &["counters", "gauges"]);
            seen[reply_variant(reply)] = true;
        }
        assert_eq!(seen, [true; 6], "a reply variant has no pinned text");

        // The one request field with a default: the root tree.
        let short: SnapfsRequest = serde_json::from_str(
            r#"{"op":"ensure_snapshot","view":"v1-1000-1000","commit":"deadbeef00000000000000000000000000000000","timeout_ms":1}"#,
        )
        .unwrap();
        assert!(matches!(
            short,
            SnapfsRequest::EnsureSnapshot(EnsureSnapshot { root_tree: None, timeout_ms: 1, .. })
        ));
        // Everything else is required. A collect without its live list
        // is refused: read as an empty list it would drop every commit.
        for refused in [
            r#"{"op":"collect"}"#,
            r#"{"op":"unpin"}"#,
            r#"{"op":"prefetch_blobs"}"#,
            r#"{"op":"ensure_snapshot","view":"v1-1000-1000","commit":"deadbeef00000000000000000000000000000000"}"#,
            r#"{"op":"ensure_snapshot","view":"v01-1000-1000","commit":"deadbeef00000000000000000000000000000000","timeout_ms":1}"#,
            r#"{"op":"collect","live":[{"commit":"deadbeef"}]}"#,
            r#"{"op":"compact"}"#,
        ] {
            assert!(serde_json::from_str::<SnapfsRequest>(refused).is_err(), "{refused}");
        }
        for refused in [
            r#"{"reply":"snapshot","root_tree":"4b825dc642cb6eb9a060e54bf8d69288fbee4904","net_requests":2,"trees_fetched":9}"#,
            r#"{"reply":"snapshot","net_requests":2,"trees_fetched":9,"pin":7}"#,
            r#"{"reply":"hello","api_version":1,"store_format":1}"#,
            r#"{"reply":"collected"}"#,
            r#"{"reply":"compacted"}"#,
        ] {
            assert!(serde_json::from_str::<SnapfsReply>(refused).is_err(), "{refused}");
        }
    }
}
