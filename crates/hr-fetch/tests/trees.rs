//! Rule 1 of the fetcher: trees arrive eagerly, in at most two requests,
//! and a root is complete only after the stream's final message and a
//! committed batch. Also the faults a tree stream can meet.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use hr_api::config::FetchConfig;
use hr_api::event::{Outcome, op};
use hr_common::Counter;
use hr_common::error::{Classify, ErrorKind};
use hr_core::{ContentId, Oid};
use hr_fetch::fake::{Call, Fault};
use hr_fetch::fetcher::{BlobOutcome, FetchError, SnapshotReady};
use hr_fetch::upstream::{
    BlobsDone, DeltaRequest, Flow, FrameSink, IngestState, LeaseGrant, RefEvent, RefQuery,
    Rejected, Resolution, SegmentCursor, SegmentMode, SegmentsDone, TreeSink, TreesDone,
};
use hr_fetch::{Upstream, UpstreamError};
use support::{
    Built, Entry, Hooked, Node, Signal, SynthServer, answer, commit_id, dir, far, file, flat,
    wait_idle,
};

/// A small tree with ignore and attribute files at two levels.
fn tree(readme: &str) -> Entry {
    dir(vec![
        (".gitignore", file("target/\n")),
        ("README.md", file(readme)),
        (
            "src",
            dir(vec![
                (".gitattributes", file("*.bin binary\n")),
                ("lib.rs", file("pub fn lib() {}\n")),
                ("deep", dir(vec![("mod.rs", file("// deep\n")), ("x.rs", file("// x\n"))])),
            ]),
        ),
        ("docs", dir(vec![("guide.md", file("# guide\n")), ("api.md", file("# api\n"))])),
    ])
}

fn assert_closure_held(node: &Node, built: &Built) {
    for (path, tree) in &built.dirs {
        assert!(node.trees.contains(tree), "tree of {path:?} is missing");
    }
    assert_eq!(node.trees.snapshot().verify().unwrap(), node.trees.stats().records);
}

fn get_trees_calls(server: &SynthServer) -> Vec<DeltaRequest> {
    server
        .upstream
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::GetTrees(request) => Some(request),
            _ => None,
        })
        .collect()
}

#[test]
fn a_closure_delta_without_have_roots_takes_two_requests_and_then_none() {
    let server = SynthServer::new("hr-fetch-trees-cold");
    let (commit, built) = server.commit(1, &tree("one\n"));
    let node = Node::new("hr-fetch-trees-cold-node", server.upstream(), FetchConfig::default());

    // The root tree is unknown: a resolve, then one closure delta.
    let ready = node.fetcher.ensure_snapshot(&commit, None, far()).unwrap();
    assert_eq!(ready, SnapshotReady { root_tree: built.root, net_requests: 2, trees_fetched: 4 });
    assert_eq!(
        server.upstream.calls(),
        [
            Call::Resolve(RefQuery { refs: vec![], commits: vec![commit], ingest: true }),
            Call::GetTrees(DeltaRequest {
                root_tree: built.root,
                have_roots: vec![],
                commit: Some(commit),
            }),
        ]
    );
    assert_eq!(node.roots.root_of(&commit), Some(built.root));
    assert_closure_held(&node, &built);
    // The ignore and attribute blobs came with the trees, and no other
    // blob did.
    for (path, (id, _)) in &built.files {
        let aux = path.ends_with(".gitignore") || path.ends_with(".gitattributes");
        assert_eq!(node.blobs.contains(id), aux, "{path}");
    }
    assert_eq!(node.content(&built.id("src/.gitattributes")), b"*.bin binary\n");

    // Complete: no request, whether or not the caller knows the root
    // (B-CREATE-NET-RPCS).
    for root in [None, Some(&built.root)] {
        let again = node.fetcher.ensure_snapshot(&commit, root, far()).unwrap();
        assert_eq!(
            again,
            SnapshotReady { root_tree: built.root, net_requests: 0, trees_fetched: 0 }
        );
    }
    assert_eq!(server.upstream.request_count(), 2);

    // The counters say what the server saw, and one event says the same.
    assert_eq!(node.counters.get(Counter::FetchRequests), 2);
    assert_eq!(node.counters.get(Counter::FetchResolveCalls), 1);
    assert_eq!(node.counters.get(Counter::FetchTreeCalls), 1);
    assert_eq!(node.counters.get(Counter::FetchTrees), 4);
    assert!(node.counters.get(Counter::FetchTreeWireBytes) > 0);
    assert_eq!(node.counters.get(Counter::FetchFailures), 0);
    let events = node.events.of(op::FETCH_TREES);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, Outcome::Ok);
    assert_eq!(events[0].commit, Some(commit.to_string()));
    assert_eq!(events[0].counters["fetch.requests"], 2);
    assert_eq!(events[0].counters["fetch.tree.count"], 4);
}

#[test]
fn a_closure_delta_with_have_roots_brings_only_what_is_new() {
    let server = SynthServer::new("hr-fetch-trees-delta");
    let (first, built_first) = server.commit(1, &tree("one\n"));
    let (second, built_second) = server.commit(2, &tree("two\n"));
    let node = Node::new("hr-fetch-trees-delta-node", server.upstream(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&first, Some(&built_first.root), far()).unwrap();

    // The caller knows the root: one request. Only the root differs.
    let ready = node.fetcher.ensure_snapshot(&second, Some(&built_second.root), far()).unwrap();
    assert_eq!(
        ready,
        SnapshotReady { root_tree: built_second.root, net_requests: 1, trees_fetched: 1 }
    );
    let calls = get_trees_calls(&server);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].have_roots, [built_first.root]);
    assert_closure_held(&node, &built_second);
    assert_eq!(node.roots.all(), [(first, built_first.root), (second, built_second.root)]);
    // The aux blobs below the have root are not sent again.
    assert_eq!(node.counters.get(Counter::FetchTrees), 5);

    // A commit with a root the node holds costs one request and no
    // record.
    let third = commit_id(3);
    server.upstream.set_commit(third, built_first.root);
    let ready = node.fetcher.ensure_snapshot(&third, None, far()).unwrap();
    assert_eq!(
        ready,
        SnapshotReady { root_tree: built_first.root, net_requests: 2, trees_fetched: 0 }
    );
    assert_eq!(node.roots.root_of(&third), Some(built_first.root));
}

#[test]
fn at_most_sixteen_have_roots_are_named_the_latest_first() {
    let server = SynthServer::new("hr-fetch-trees-sixteen");
    let node = Node::new("hr-fetch-trees-sixteen-node", server.upstream(), FetchConfig::default());
    let mut roots = Vec::new();
    for number in 0..19u16 {
        let (commit, built) = server.commit(number, &tree(&format!("readme {number}\n")));
        node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
        roots.push(built.root);
    }
    let calls = get_trees_calls(&server);
    assert_eq!(calls[5].have_roots, roots[..5].iter().rev().copied().collect::<Vec<_>>());
    let last = &calls[18].have_roots;
    assert_eq!(last.len(), hr_proto::MAX_HAVE_ROOTS);
    assert_eq!(*last, roots[2..18].iter().rev().copied().collect::<Vec<_>>());
}

#[test]
fn a_resolve_that_cannot_mount_ends_with_its_reason_and_one_request() {
    let server = SynthServer::new("hr-fetch-trees-resolve");
    let (pending, _) = server.commit(1, &tree("pending\n"));
    let node = Node::new("hr-fetch-trees-resolve-node", server.upstream(), FetchConfig::default());

    let unknown = node.fetcher.ensure_snapshot(&commit_id(9), None, far()).unwrap_err();
    assert!(matches!(unknown, FetchError::NotOnServer { .. }), "{unknown}");
    assert_eq!((unknown.kind(), unknown.code()), (ErrorKind::Missing, "fetch.not_on_server"));

    let refused = commit_id(8);
    server.upstream.set_commit_state(refused, IngestState::Refused, "filter=crypt");
    let error = node.fetcher.ensure_snapshot(&refused, None, far()).unwrap_err();
    assert!(
        matches!(&error, FetchError::Refused { commit, reason } if *commit == refused && reason == "filter=crypt"),
        "{error}"
    );
    assert_eq!(error.kind(), ErrorKind::Refused);

    // Known and never ingested: the bound of the call passed.
    let waiting = commit_id(7);
    server.upstream.set_commit_state(waiting, IngestState::Pending, "");
    let error = node.fetcher.ensure_snapshot(&waiting, None, far()).unwrap_err();
    assert!(matches!(error, FetchError::Timeout { .. }), "{error}");
    assert_eq!(error.kind(), ErrorKind::Unavailable);

    assert_eq!(server.upstream.request_count(), 3);
    assert_eq!(node.roots.all(), []);
    assert_eq!(node.counters.get(Counter::FetchFailures), 3);
    assert_eq!(
        node.events.of(op::FETCH_TREES).iter().filter(|e| e.outcome == Outcome::Error).count(),
        3
    );

    // A pending commit the server can ingest is ingested by the resolve.
    server.upstream.set_commit_state(pending, IngestState::Pending, "");
    assert_eq!(node.fetcher.ensure_snapshot(&pending, None, far()).unwrap().net_requests, 2);
}

#[test]
fn a_deadline_that_has_passed_makes_no_request() {
    let server = SynthServer::new("hr-fetch-trees-deadline");
    let (commit, built) = server.commit(1, &tree("late\n"));
    let node = Node::new("hr-fetch-trees-deadline-node", server.upstream(), FetchConfig::default());
    let past = Instant::now();
    for root in [None, Some(&built.root)] {
        let error = node.fetcher.ensure_snapshot(&commit, root, past).unwrap_err();
        assert!(matches!(error, FetchError::Timeout { .. }), "{error}");
        assert_eq!(error.code(), "fetch.timeout");
    }
    assert_eq!(server.upstream.request_count(), 0);
}

#[test]
fn a_cut_tree_stream_marks_nothing_and_stores_nothing() {
    let server = SynthServer::new("hr-fetch-trees-cut");
    let (commit, built) = server.commit(1, &tree("cut\n"));
    let node = Node::new("hr-fetch-trees-cut-node", server.upstream(), FetchConfig::default());
    // Every length a stream can break at: between two records, and
    // inside the aux frames that follow them.
    let whole = {
        let probe =
            Node::new("hr-fetch-trees-cut-probe", server.upstream(), FetchConfig::default());
        probe.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
        probe.counters.get(Counter::FetchTreeWireBytes)
    };
    for cut in 0..whole {
        server.upstream.clear_faults();
        server.upstream.inject(Fault::CutAfter(cut));
        let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
        assert!(
            matches!(error, FetchError::Upstream(UpstreamError::Unavailable(_))),
            "cut at {cut}: {error}"
        );
        assert_eq!(error.kind(), ErrorKind::Unavailable);
        assert_eq!(node.roots.root_of(&commit), None, "cut at {cut}");
        assert_eq!(node.trees.stats().records, 0, "cut at {cut}");
    }
    // Nothing is remembered: the next call fetches the whole delta.
    server.upstream.clear_faults();
    let ready = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    assert_eq!((ready.net_requests, ready.trees_fetched), (1, 4));
    assert_closure_held(&node, &built);
}

#[test]
fn a_corrupt_tree_record_is_refused_and_nothing_of_the_stream_is_kept() {
    let server = SynthServer::new("hr-fetch-trees-corrupt");
    let (commit, built) = server.commit(1, &tree("corrupt\n"));
    let node = Node::new("hr-fetch-trees-corrupt-node", server.upstream(), FetchConfig::default());
    for path in ["", "src", "src/deep", "docs"] {
        server.upstream.clear_faults();
        server.upstream.inject(Fault::CorruptTree(built.dirs[path]));
        let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
        assert!(matches!(error, FetchError::Corrupt(_)), "{path:?}: {error}");
        assert_eq!((error.kind(), error.code()), (ErrorKind::Corrupt, "fetch.corrupt"));
        assert_eq!(node.roots.root_of(&commit), None);
        assert_eq!(node.trees.stats().records, 0, "{path:?}");
    }
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 4);

    // A corrupt aux frame fails the stream too: it is not skipped.
    server.upstream.clear_faults();
    server.upstream.inject(Fault::CorruptBlob(built.id(".gitignore")));
    let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
    assert!(matches!(error, FetchError::Corrupt(_)), "{error}");
    assert_eq!(node.trees.stats().records, 0);
    assert!(!node.blobs.contains(&built.id(".gitignore")));

    server.upstream.clear_faults();
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    assert_closure_held(&node, &built);
}

#[test]
fn a_server_down_or_of_another_store_format_fails_closed_on_the_first_call() {
    let server = SynthServer::new("hr-fetch-trees-version");
    let (commit, built) = server.commit(1, &tree("version\n"));
    let node = Node::new("hr-fetch-trees-version-node", server.upstream(), FetchConfig::default());

    // snapfs is given the root by the agent and never resolves: the
    // refusal must come from `GetTrees` itself.
    server.upstream.inject(Fault::StoreFormat(hr_store::FORMAT_VERSION + 1));
    let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
    assert!(matches!(error, FetchError::Upstream(UpstreamError::Version(_))), "{error}");
    assert_eq!((error.kind(), error.code()), (ErrorKind::Unsupported, "upstream.version"));
    let calls = server.upstream.calls();
    assert_eq!(calls.len(), 1);
    assert!(matches!(calls[0], Call::GetTrees(_)));
    assert_eq!(node.trees.stats().records, 0);

    // The format the node reads is no fault.
    server.upstream.clear_faults();
    server.upstream.inject(Fault::StoreFormat(hr_store::FORMAT_VERSION));
    server.upstream.inject(Fault::Down);
    let error = node.fetcher.ensure_snapshot(&commit, None, far()).unwrap_err();
    assert!(matches!(error, FetchError::Upstream(UpstreamError::Unavailable(_))), "{error}");
    assert_eq!((error.kind(), error.code()), (ErrorKind::Unavailable, "upstream.unavailable"));
    assert_eq!(node.roots.all(), []);

    server.upstream.clear_faults();
    node.fetcher.ensure_snapshot(&commit, None, far()).unwrap();
}

#[test]
fn a_slow_server_is_waited_for_and_a_stream_past_the_deadline_is_given_up() {
    let server = SynthServer::new("hr-fetch-trees-slow");
    let (commit, built) = server.commit(1, &tree("slow\n"));
    let node = Node::new("hr-fetch-trees-slow-node", server.upstream(), FetchConfig::default());
    server.upstream.inject(Fault::Delay(Duration::from_millis(30)));
    // The call sleeps past the deadline; the first record that arrives
    // after it ends the transfer, and nothing is kept.
    let deadline = Instant::now() + Duration::from_millis(5);
    let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), deadline).unwrap_err();
    assert!(matches!(error, FetchError::Timeout { .. }), "{error}");
    assert_eq!(node.trees.stats().records, 0);
    assert_eq!(node.roots.root_of(&commit), None);
    // With time to spare the slow server is simply slow.
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    assert_closure_held(&node, &built);
}

/// A server that leaves one tree record out of a closure delta and
/// says the stream is complete.
struct Omits {
    inner: Arc<dyn Upstream>,
    tree: Oid,
}

struct Filter<'a> {
    sink: &'a mut dyn TreeSink,
    tree: Oid,
    dropped: u64,
}

impl TreeSink for Filter<'_> {
    fn record(&mut self, record: &[u8]) -> Result<(), Rejected> {
        if hr_store::TreeView::parse(record).unwrap().oid() == self.tree {
            self.dropped += 1;
            return Ok(());
        }
        self.sink.record(record)
    }

    fn aux_frames(&mut self, piece: &[u8]) -> Result<(), Rejected> {
        self.sink.aux_frames(piece)
    }
}

impl Upstream for Omits {
    fn resolve(&self, query: &RefQuery) -> Result<Resolution, UpstreamError> {
        self.inner.resolve(query)
    }

    fn watch_refs(
        &self,
        patterns: &[String],
        cursor: u64,
        on_event: &mut dyn FnMut(RefEvent) -> Flow,
    ) -> Result<(), UpstreamError> {
        self.inner.watch_refs(patterns, cursor, on_event)
    }

    fn get_trees(
        &self,
        request: &DeltaRequest,
        sink: &mut dyn TreeSink,
    ) -> Result<TreesDone, UpstreamError> {
        let mut filter = Filter { sink, tree: self.tree, dropped: 0 };
        let done = self.inner.get_trees(request, &mut filter)?;
        Ok(TreesDone { records: done.records - filter.dropped, ..done })
    }

    fn get_blobs(
        &self,
        ids: &[ContentId],
        sink: &mut dyn FrameSink,
    ) -> Result<BlobsDone, UpstreamError> {
        self.inner.get_blobs(ids, sink)
    }

    fn get_segments(
        &self,
        request: &DeltaRequest,
        mode: SegmentMode,
        cursor: &mut SegmentCursor,
        sink: &mut dyn FrameSink,
    ) -> Result<SegmentsDone, UpstreamError> {
        self.inner.get_segments(request, mode, cursor, sink)
    }

    fn lease(&self, commits: &[Oid], duration: Duration) -> Result<Vec<LeaseGrant>, UpstreamError> {
        self.inner.lease(commits, duration)
    }
}

#[test]
fn a_closure_with_a_tree_left_out_is_refused_whole() {
    let server = SynthServer::new("hr-fetch-trees-omit");
    let (commit, built) = server.commit(1, &tree("omit\n"));
    for path in ["", "src", "src/deep"] {
        let lying = Arc::new(Omits { inner: server.upstream(), tree: built.dirs[path] });
        let node = Node::new("hr-fetch-trees-omit-node", lying, FetchConfig::default());
        let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
        assert!(
            matches!(&error, FetchError::Corrupt(reason) if reason.contains("lacks tree")),
            "{path:?}: {error}"
        );
        assert_eq!(node.roots.root_of(&commit), None);
        assert_eq!(node.trees.stats().records, 0, "{path:?}");
        assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 1);
    }
    // A stream that states another number of records than it carried.
    struct Miscounts(Arc<dyn Upstream>);
    impl Upstream for Miscounts {
        fn resolve(&self, query: &RefQuery) -> Result<Resolution, UpstreamError> {
            self.0.resolve(query)
        }
        fn watch_refs(
            &self,
            patterns: &[String],
            cursor: u64,
            on_event: &mut dyn FnMut(RefEvent) -> Flow,
        ) -> Result<(), UpstreamError> {
            self.0.watch_refs(patterns, cursor, on_event)
        }
        fn get_trees(
            &self,
            request: &DeltaRequest,
            sink: &mut dyn TreeSink,
        ) -> Result<TreesDone, UpstreamError> {
            let done = self.0.get_trees(request, sink)?;
            Ok(TreesDone { records: done.records + 1, ..done })
        }
        fn get_blobs(
            &self,
            ids: &[ContentId],
            sink: &mut dyn FrameSink,
        ) -> Result<BlobsDone, UpstreamError> {
            self.0.get_blobs(ids, sink)
        }
        fn get_segments(
            &self,
            request: &DeltaRequest,
            mode: SegmentMode,
            cursor: &mut SegmentCursor,
            sink: &mut dyn FrameSink,
        ) -> Result<SegmentsDone, UpstreamError> {
            self.0.get_segments(request, mode, cursor, sink)
        }
        fn lease(
            &self,
            commits: &[Oid],
            duration: Duration,
        ) -> Result<Vec<LeaseGrant>, UpstreamError> {
            self.0.lease(commits, duration)
        }
    }
    let node = Node::new(
        "hr-fetch-trees-miscount-node",
        Arc::new(Miscounts(server.upstream())),
        FetchConfig::default(),
    );
    let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
    assert!(matches!(error, FetchError::Corrupt(_)), "{error}");
    assert_eq!(node.trees.stats().records, 0);
}

#[test]
fn two_callers_of_one_commit_share_one_fetch_and_its_roots_are_in_use_meanwhile() {
    let server = SynthServer::new("hr-fetch-trees-shared");
    let (first, built_first) = server.commit(1, &tree("first\n"));
    let (second, built_second) = server.commit(2, &tree("second\n"));
    let node = Arc::new(Node::new(
        "hr-fetch-trees-shared-node",
        server.upstream(),
        FetchConfig::default(),
    ));
    node.fetcher.ensure_snapshot(&first, Some(&built_first.root), far()).unwrap();
    assert_eq!(node.fetcher.roots_in_use(), []);

    server.upstream.pause();
    let root = built_second.root;
    let callers: Vec<_> = (0..2)
        .map(|_| {
            let node = node.clone();
            std::thread::spawn(move || node.fetcher.ensure_snapshot(&second, Some(&root), far()))
        })
        .collect();
    // One call is held at the server. The other caller waits for it or
    // has not started; either way it will find the commit being fetched.
    assert!(server.upstream.wait_for_requests(2, support::FAR));
    let mut in_use = vec![built_first.root, built_second.root];
    in_use.sort_unstable();
    assert_eq!(node.fetcher.roots_in_use(), in_use);
    server.upstream.resume();
    let mut requests: Vec<u64> =
        callers.into_iter().map(|caller| caller.join().unwrap().unwrap().net_requests).collect();
    requests.sort_unstable();
    assert_eq!(requests, [0, 1]);
    assert_eq!(get_trees_calls(&server).len(), 2);
    assert_eq!(node.fetcher.roots_in_use(), []);
}

#[test]
fn a_full_store_refuses_new_trees() {
    let server = SynthServer::new("hr-fetch-trees-full");
    let (first, built_first) = server.commit(1, &tree("first\n"));
    let (second, built_second) = server.commit(2, &tree("second\n"));
    let node = Node::new("hr-fetch-trees-full-node", server.upstream(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&first, Some(&built_first.root), far()).unwrap();
    node.fetcher.set_store_limit(Some(1));
    let requests = server.upstream.request_count();
    let error = node.fetcher.ensure_snapshot(&second, Some(&built_second.root), far()).unwrap_err();
    assert!(matches!(error, FetchError::StoreFull(_)), "{error}");
    assert_eq!((error.kind(), error.code()), (ErrorKind::Refused, "fetch.store_full"));
    assert_eq!(server.upstream.request_count(), requests);
    // What is complete stays creatable.
    assert_eq!(node.fetcher.ensure_snapshot(&first, None, far()).unwrap().net_requests, 0);
    node.fetcher.set_store_limit(None);
    node.fetcher.ensure_snapshot(&second, Some(&built_second.root), far()).unwrap();
}

#[test]
fn a_given_root_that_contradicts_the_roots_file_is_refused() {
    let server = SynthServer::new("hr-fetch-trees-contradict");
    let (commit, built) = server.commit(1, &tree("root\n"));
    let node =
        Node::new("hr-fetch-trees-contradict-node", server.upstream(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    let other = built.dirs["src"];
    let error = node.fetcher.ensure_snapshot(&commit, Some(&other), far()).unwrap_err();
    assert!(matches!(error, FetchError::Corrupt(_)), "{error}");
    assert_eq!(node.roots.root_of(&commit), Some(built.root));
}

/// Every wait has a deadline: the aux part of a tree stream ends at the
/// caller's deadline like the records do.
#[test]
fn a_tree_stream_ends_at_the_deadline_during_its_aux_frames() {
    let server = SynthServer::new("hr-fetch-trees-aux-deadline");
    let (commit, built) = server.commit(1, &dir(vec![("a.txt", file("a\n"))]));
    // Honest frames to send as the aux part: many small blobs.
    let (_, filler) = server.commit(2, &flat(1500, "aux deadline"));
    let frames: Vec<Vec<u8>> = {
        let blobs = server.blobs.snapshot();
        filler.files.values().map(|(id, _)| blobs.frame(id).unwrap().as_bytes().to_vec()).collect()
    };
    let hooked = Hooked::new(&server.upstream);
    let node =
        Node::new("hr-fetch-trees-aux-deadline-node", hooked.clone(), FetchConfig::default());
    let taken = Arc::new(AtomicUsize::new(0));
    hooked.on_trees({
        let taken = taken.clone();
        move |inner, request, sink| {
            let done = inner.get_trees(request, sink)?;
            // One small aux frame every 2 ms for 3 s: a long aux part
            // on a slow link. Then the final message.
            let started = Instant::now();
            for frame in &frames {
                if started.elapsed() >= Duration::from_secs(3) {
                    break;
                }
                sink.aux_frames(frame).map_err(UpstreamError::Rejected)?;
                taken.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(done)
        }
    });
    let started = Instant::now();
    let error = node
        .fetcher
        .ensure_snapshot(&commit, Some(&built.root), started + Duration::from_millis(300))
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(matches!(&error, FetchError::Timeout { what } if what.contains("tree")), "{error}");
    // Far below the 3 s the server would have gone on for.
    assert!(elapsed < Duration::from_millis(1500), "returned after {elapsed:?}");
    assert!(taken.load(Ordering::SeqCst) < 1000);
    // Nothing of the stream is kept: no tree, no root, no aux blob.
    assert_eq!(node.roots.root_of(&commit), None);
    assert_eq!(node.trees.stats().records, 0);
    assert_eq!(node.blobs.stats().frames, 0);
}

/// Nothing is remembered about a failure: a tree stream that fails
/// after one of its aux frames answered a READ lets go of that frame,
/// and the next READ of the blob asks the server.
#[test]
fn a_failed_tree_stream_keeps_no_frame_for_later_reads() {
    const IGNORE: &str = "target/\nan ignore file two commits share\n";
    let server = SynthServer::new("hr-fetch-trees-leak");
    // Commit 1 holds the content under a name that is not an aux name;
    // commit 2 holds the same content as `.gitignore`.
    let (commit1, built1) =
        server.commit(1, &dir(vec![("copy-of-ignore", file(IGNORE)), ("x.txt", file("x\n"))]));
    let (commit2, built2) = server.commit(
        2,
        &dir(vec![
            (".gitignore", file(IGNORE)),
            ("y.txt", file("y\n")),
            ("sub", dir(vec![(".gitignore", file("sub ignore\n")), ("z.txt", file("z\n"))])),
        ]),
    );
    let id = built1.id("copy-of-ignore");
    assert_eq!(id, built2.id(".gitignore"));

    let hooked = Hooked::new(&server.upstream);
    let node = Node::new("hr-fetch-trees-leak-node", hooked.clone(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit1, Some(&built1.root), far()).unwrap();
    let want = built1.want(commit1, "copy-of-ignore");

    // Blob batches are held and then fail: only the tree stream brings
    // the blob.
    let blobs_entered = Signal::new();
    let blobs_release = Signal::new();
    hooked.on_blobs({
        let entered = blobs_entered.clone();
        let release = blobs_release.clone();
        move |_, _, _| {
            entered.set();
            release.wait();
            Err(UpstreamError::Unavailable("blob batches are down".to_owned()))
        }
    });
    // The tree stream of commit 2 carries everything and loses its
    // final message.
    hooked.on_trees(|inner, request, sink| {
        inner.get_trees(request, sink)?;
        Err(UpstreamError::Unavailable("the tree stream lost its final message".to_owned()))
    });

    let first = node.ask(&want, 1);
    blobs_entered.wait();
    let error = node.fetcher.ensure_snapshot(&commit2, Some(&built2.root), far()).unwrap_err();
    assert!(matches!(error, FetchError::Upstream(UpstreamError::Unavailable(_))), "{error}");
    assert_eq!(node.roots.root_of(&commit2), None);
    // The aux frame verified and answered the READ that waited.
    assert!(matches!(answer(&first), Ok(BlobOutcome::Unstored(_))));
    blobs_release.set();
    wait_idle(&node);

    // From here on the server is honest and its blob batches are
    // counted. The frame of the failed stream is gone: the next READ
    // makes a request and the blob is stored.
    hooked.clear();
    let blob_calls = Arc::new(AtomicUsize::new(0));
    hooked.on_blobs({
        let blob_calls = blob_calls.clone();
        move |inner, ids, sink| {
            blob_calls.fetch_add(1, Ordering::SeqCst);
            inner.get_blobs(ids, sink)
        }
    });
    assert!(!node.blobs.contains(&id));
    assert!(node.read(&want, 2).is_ok());
    assert_eq!(blob_calls.load(Ordering::SeqCst), 1, "the read was answered from memory");
    node.events.wait_for(op::FETCH_BLOBS, 2);
    assert!(node.blobs.contains(&id));
    assert_eq!(node.read(&want, 3).unwrap(), BlobOutcome::Stored);
    assert_eq!(blob_calls.load(Ordering::SeqCst), 1);
}

/// A resolve asks about one commit. An item that names another commit
/// is not an answer to the question, whatever root tree it states.
#[test]
fn a_resolve_item_of_another_commit_is_refused() {
    let server = SynthServer::new("hr-fetch-trees-resolve-other");
    let (asked, built_asked) = server.commit(1, &dir(vec![("one.txt", file("one\n"))]));
    let (other, _) = server.commit(2, &dir(vec![("two.txt", file("two\n"))]));
    let hooked = Hooked::new(&server.upstream);
    let node =
        Node::new("hr-fetch-trees-resolve-other-node", hooked.clone(), FetchConfig::default());
    hooked.on_resolve(move |inner, query| {
        inner.resolve(&RefQuery { refs: Vec::new(), commits: vec![other], ingest: query.ingest })
    });
    let error = node.fetcher.ensure_snapshot(&asked, None, far()).unwrap_err();
    assert!(
        matches!(&error, FetchError::Upstream(UpstreamError::Malformed(reason))
            if reason.contains(&other.to_string())),
        "{error}"
    );
    assert_eq!(error.kind(), ErrorKind::Corrupt);
    // One request, no closure delta, and nothing is marked.
    assert_eq!(server.upstream.request_count(), 1);
    assert_eq!(node.roots.root_of(&asked), None);
    assert_eq!(node.trees.stats().records, 0);
    // The honest answer mounts the commit with its own root.
    hooked.clear();
    let ready = node.fetcher.ensure_snapshot(&asked, None, far()).unwrap();
    assert_eq!(ready.root_tree, built_asked.root);
}

/// The final message of a tree stream states how many aux frames the
/// stream carried, as it states the records. Another number is refused
/// whole.
#[test]
fn a_tree_stream_that_states_another_number_of_aux_frames_is_refused() {
    let server = SynthServer::new("hr-fetch-trees-aux-count");
    let (commit, built) = server.commit(1, &tree("aux count\n"));
    let hooked = Hooked::new(&server.upstream);
    let node = Node::new("hr-fetch-trees-aux-count-node", hooked.clone(), FetchConfig::default());
    hooked.on_trees(|inner, request, sink| {
        let done = inner.get_trees(request, sink)?;
        assert_eq!(done.aux_blobs, 2);
        Ok(TreesDone { aux_blobs: done.aux_blobs + 1, ..done })
    });
    let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
    assert!(
        matches!(&error, FetchError::Corrupt(reason) if reason.contains("2 aux frames and states 3")),
        "{error}"
    );
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 1);
    assert_eq!(node.roots.root_of(&commit), None);
    assert_eq!(node.trees.stats().records, 0);
    assert_eq!(node.blobs.stats().frames, 0);
    hooked.clear();
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    assert_closure_held(&node, &built);
    assert_eq!(node.blobs.stats().frames, 2);
}

/// The aux blobs are a head start, not part of the closure: a store
/// that cannot take them does not fail the closure. It is counted and
/// named in the closure's event all the same: a fallback is never
/// silent.
#[cfg(unix)]
#[test]
fn a_store_that_cannot_take_the_aux_blobs_is_named_in_the_event_of_the_closure() {
    use std::os::unix::fs::PermissionsExt;

    let server = SynthServer::new("hr-fetch-trees-aux-store");
    let (commit, built) = server.commit(1, &tree("aux store\n"));
    let node =
        Node::new("hr-fetch-trees-aux-store-node", server.upstream(), FetchConfig::default());
    let blobs_dir = node.dir.path().join("store/blobs");
    let mode = std::fs::metadata(&blobs_dir).unwrap().permissions().mode();
    std::fs::set_permissions(&blobs_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    // A user that may write anywhere (root) cannot make the store
    // refuse this way.
    let probe = blobs_dir.join("probe");
    if std::fs::write(&probe, b"").is_ok() {
        std::fs::remove_file(&probe).unwrap();
        std::fs::set_permissions(&blobs_dir, std::fs::Permissions::from_mode(mode)).unwrap();
        println!("SKIPPED: this user can write into a read-only directory");
        return;
    }
    let ready = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far());
    std::fs::set_permissions(&blobs_dir, std::fs::Permissions::from_mode(mode)).unwrap();
    assert_eq!(ready.unwrap().trees_fetched, 4);
    assert_closure_held(&node, &built);
    assert_eq!(node.roots.root_of(&commit), Some(built.root));
    assert_eq!(node.blobs.stats().frames, 0);
    assert_eq!(node.counters.get(Counter::FetchFailures), 1);
    assert_eq!(node.counters.get(Counter::FetchBlobs), 0);
    let event = &node.events.of(op::FETCH_TREES)[0];
    assert_eq!(event.outcome, Outcome::Ok);
    let named = event.fields["store_error"].as_str().unwrap();
    assert!(named.contains("store/blobs"), "{named}");

    // A closure whose aux blob was stored names no store failure.
    let other = dir(vec![(".gitignore", file("another ignore file\n")), ("z.txt", file("z\n"))]);
    let (next, built_next) = server.commit(2, &other);
    node.fetcher.ensure_snapshot(&next, Some(&built_next.root), far()).unwrap();
    assert!(!node.events.of(op::FETCH_TREES)[1].fields.contains_key("store_error"));
    assert_eq!(node.blobs.stats().frames, 1);
}

/// Passes a tree stream on and keeps its first record.
struct FirstRecord<'a> {
    sink: &'a mut dyn TreeSink,
    first: Option<Vec<u8>>,
}

impl TreeSink for FirstRecord<'_> {
    fn record(&mut self, record: &[u8]) -> Result<(), Rejected> {
        if self.first.is_none() {
            self.first = Some(record.to_vec());
        }
        self.sink.record(record)
    }

    fn aux_frames(&mut self, piece: &[u8]) -> Result<(), Rejected> {
        self.sink.aux_frames(piece)
    }
}

/// The deadline of `ensure_snapshot` bounds the records too. The tree
/// has no ignore or attribute file, so the stream has no aux part:
/// only the look at the deadline on a record can end it.
#[test]
fn a_tree_stream_ends_at_the_deadline_during_its_records() {
    let server = SynthServer::new("hr-fetch-trees-record-deadline");
    let tree = dir(vec![("a.txt", file("a\n")), ("d", dir(vec![("b.txt", file("b\n"))]))]);
    let (commit, built) = server.commit(1, &tree);
    let hooked = Hooked::new(&server.upstream);
    let node =
        Node::new("hr-fetch-trees-record-deadline-node", hooked.clone(), FetchConfig::default());
    let long = Duration::from_secs(3);
    hooked.on_trees(move |inner, request, sink| {
        let mut first = FirstRecord { sink, first: None };
        let done = inner.get_trees(request, &mut first)?;
        let record = first.first.clone().expect("the stream carried a record");
        // The same honest record again and again, then the final
        // message.
        let started = Instant::now();
        while started.elapsed() < long {
            first.sink.record(&record)?;
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(done)
    });
    let started = Instant::now();
    let error = node
        .fetcher
        .ensure_snapshot(&commit, Some(&built.root), started + Duration::from_millis(200))
        .unwrap_err();
    assert!(matches!(error, FetchError::Timeout { .. }), "{error}");
    assert!(started.elapsed() < long / 2, "returned after {:?}", started.elapsed());
    assert_eq!((node.roots.root_of(&commit), node.trees.stats().records), (None, 0));
}

/// A caller that waits for another caller's fetch of the same commit
/// ends at its own deadline, and makes no request.
#[test]
fn a_caller_that_waits_for_another_callers_fetch_ends_at_its_own_deadline() {
    let server = SynthServer::new("hr-fetch-trees-waiting-caller");
    let (commit, built) = server.commit(1, &tree("waiting\n"));
    let node = Arc::new(Node::new(
        "hr-fetch-trees-waiting-caller-node",
        server.upstream(),
        FetchConfig::default(),
    ));
    let root = built.root;
    server.upstream.pause();
    let first = {
        let node = node.clone();
        std::thread::spawn(move || node.fetcher.ensure_snapshot(&commit, Some(&root), far()))
    };
    assert!(server.upstream.wait_for_requests(1, support::FAR));
    // The second caller: on a thread, so that a caller that never
    // returned fails the test and does not hang it.
    let (results, receiver) = std::sync::mpsc::channel();
    let second = {
        let node = node.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            let deadline = started + Duration::from_millis(200);
            let result = node.fetcher.ensure_snapshot(&commit, Some(&root), deadline);
            let _ = results.send((result, started.elapsed()));
        })
    };
    let outcome = receiver.recv_timeout(Duration::from_secs(10));
    server.upstream.resume();
    assert_eq!(first.join().unwrap().unwrap().net_requests, 1);
    second.join().unwrap();
    let (result, elapsed) = outcome.expect("the waiting caller did not end at its deadline");
    let error = result.unwrap_err();
    assert!(matches!(&error, FetchError::Timeout { what } if what.contains("closure")), "{error}");
    assert!(elapsed >= Duration::from_millis(200), "{elapsed:?}");
    assert_eq!(server.upstream.request_count(), 1);
}

/// A tree stream whose aux part ends inside a frame is refused, also
/// when the records and aux frames it states are the ones it carried.
#[test]
fn a_tree_stream_that_ends_inside_an_aux_frame_is_refused() {
    let server = SynthServer::new("hr-fetch-trees-inside-aux");
    let (commit, built) = server.commit(1, &tree("inside\n"));
    let start_of_a_frame: Vec<u8> = {
        let blobs = server.blobs.snapshot();
        blobs.frame(&built.id("README.md")).unwrap().as_bytes()[..10].to_vec()
    };
    let hooked = Hooked::new(&server.upstream);
    let node = Node::new("hr-fetch-trees-inside-aux-node", hooked.clone(), FetchConfig::default());
    hooked.on_trees(move |inner, request, sink| {
        let done = inner.get_trees(request, sink)?;
        sink.aux_frames(&start_of_a_frame)?;
        Ok(done)
    });
    let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
    assert!(
        matches!(&error, FetchError::Corrupt(reason) if reason.contains("ended inside a frame")),
        "{error}"
    );
    assert_eq!((node.roots.all(), node.trees.stats().records), (vec![], 0));
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 1);
    // The honest stream is taken.
    hooked.clear();
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    assert_closure_held(&node, &built);
}
