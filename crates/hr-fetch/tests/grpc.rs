//! `GrpcUpstream` over a loopback HTTP/2 connection: the six calls, the
//! version metadata, the stream rules and the faults, against the test
//! server of `support/server.rs`, which serves a `FakeUpstream`, and
//! against the scripted server of `support/liar.rs`, which says what a
//! test writes down.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/liar.rs"]
mod liar;
#[path = "support/server.rs"]
mod server;
mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use hr_api::config::{FetchConfig, ServerEndpoint};
use hr_common::error::{Classify, ErrorKind};
use hr_core::{ContentId, Oid};
use hr_fetch::fake::Fault;
use hr_fetch::fetcher::{BlobOutcome, FetchError, PrefetchReport};
use hr_fetch::upstream::{
    DeltaRequest, Flow, FrameSink, IngestState, RefQuery, Rejected, SegmentCursor, SegmentMode,
    TreeSink,
};
use hr_fetch::{GrpcUpstream, Upstream, UpstreamError};
use liar::{LiarServer, Seg};
use server::TestServer;
use support::{
    Built, Entry, FAR, Node, Scripted, SynthServer, commit_id, dir, far, file, flat, lone,
};

fn tree(readme: &str) -> Entry {
    dir(vec![
        (".gitignore", file("target/\n")),
        ("README.md", file(readme)),
        (
            "src",
            dir(vec![
                ("lib.rs", file("pub fn lib() {}\n")),
                ("main.rs", file("fn main() {}\n")),
                ("deep", dir(vec![("a.rs", file("// a\n")), ("b.rs", file("// b\n"))])),
            ]),
        ),
        ("docs", dir(vec![("guide.md", file(&"guide line\n".repeat(400)))])),
    ])
}

fn client(server: &TestServer, call_timeout_ms: u64) -> Arc<GrpcUpstream> {
    let endpoint =
        ServerEndpoint { endpoint: server.endpoint(), connect_timeout_ms: 2_000, call_timeout_ms };
    Arc::new(GrpcUpstream::new(&endpoint, "fixture").unwrap().with_node("node-under-test"))
}

/// A sink that keeps what it is given.
#[derive(Default)]
struct Kept {
    records: Vec<Vec<u8>>,
    aux: Vec<u8>,
    frames: Vec<u8>,
}

impl TreeSink for Kept {
    fn record(&mut self, record: &[u8]) -> Result<(), Rejected> {
        self.records.push(record.to_vec());
        Ok(())
    }

    fn aux_frames(&mut self, piece: &[u8]) -> Result<(), Rejected> {
        self.aux.extend_from_slice(piece);
        Ok(())
    }
}

impl FrameSink for Kept {
    fn frames(&mut self, piece: &[u8]) -> Result<(), Rejected> {
        self.frames.extend_from_slice(piece);
        Ok(())
    }
}

fn delta(built: &Built, commit: Oid) -> DeltaRequest {
    DeltaRequest { root_tree: built.root, have_roots: vec![], commit: Some(commit) }
}

#[test]
fn each_of_the_six_calls_carries_what_the_server_sent_and_states_its_versions() {
    let fake = SynthServer::new("hr-fetch-grpc-six");
    let (commit, built) = fake.commit(1, &tree("six\n"));
    fake.upstream.set_ref("refs/heads/main", commit, built.root);
    fake.upstream.set_ref("refs/tags/v1", commit, built.root);
    fake.upstream.set_mirror_url("https://mirror.example/monorepo.git");
    fake.upstream.set_piece_bytes(100);
    let server = TestServer::start(fake.upstream());
    let grpc = client(&server, 10_000);
    let direct = &fake.upstream;

    // ResolveRef: refs and commits, known and unknown.
    let query = RefQuery {
        refs: vec!["refs/heads/main".into(), "refs/heads/none".into()],
        commits: vec![commit, commit_id(9)],
        ingest: true,
    };
    let resolution = grpc.resolve(&query).unwrap();
    assert_eq!(resolution, direct.resolve(&query).unwrap());
    assert_eq!(resolution.server.mirror_url, "https://mirror.example/monorepo.git");
    assert_eq!(resolution.items[0].root_tree, Some(built.root));
    assert_eq!(resolution.items[1].state, IngestState::Unknown);

    // Lease: a grant and a commit the server does not have.
    let commits = [commit, commit_id(9)];
    let grants = grpc.lease(&commits, Duration::from_secs(3600)).unwrap();
    assert_eq!(grants, direct.lease(&commits, Duration::from_secs(3600)).unwrap());
    assert!(grants[0].kept_until_unix_secs.is_some() && grants[1].kept_until_unix_secs.is_none());

    // WatchRefs: the events after the cursor that match, then
    // heartbeats until the consumer stops.
    let mut events = Vec::new();
    grpc.watch_refs(&["refs/heads/*".to_owned()], 0, &mut |event| {
        let heartbeat = event.name.is_none();
        events.push(event);
        if heartbeat { Flow::Stop } else { Flow::Continue }
    })
    .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].name.as_deref(), Some("refs/heads/main"));
    assert_eq!((events[0].new_commit, events[0].root_tree), (Some(commit), Some(built.root)));
    assert_eq!((events[1].name.as_deref(), events[1].cursor), (None, 2));

    // GetTrees, GetBlobs and GetSegments: byte for byte what the fake
    // hands a sink directly.
    let (mut over_grpc, mut directly) = (Kept::default(), Kept::default());
    let done = grpc.get_trees(&delta(&built, commit), &mut over_grpc).unwrap();
    assert_eq!(done, direct.get_trees(&delta(&built, commit), &mut directly).unwrap());
    assert_eq!((done.records, done.aux_blobs), (4, 1));
    assert_eq!((&over_grpc.records, &over_grpc.aux), (&directly.records, &directly.aux));

    let ids: Vec<ContentId> = built.files.values().map(|(id, _)| *id).collect();
    let mut asked = ids.clone();
    asked.push(support::blob_id(b"not on the server"));
    let done = grpc.get_blobs(&asked, &mut over_grpc).unwrap();
    assert_eq!(done, direct.get_blobs(&asked, &mut directly).unwrap());
    assert_eq!(done.missing, asked[ids.len()..]);
    assert_eq!(over_grpc.frames, directly.frames);

    let (mut over_grpc, mut directly) = (Kept::default(), Kept::default());
    let (mut cursor, mut direct_cursor) = (SegmentCursor::default(), SegmentCursor::default());
    let request = delta(&built, commit);
    let done =
        grpc.get_segments(&request, SegmentMode::Checkpoint, &mut cursor, &mut over_grpc).unwrap();
    let direct_done = direct
        .get_segments(&request, SegmentMode::Checkpoint, &mut direct_cursor, &mut directly)
        .unwrap();
    assert_eq!((done, &cursor), (direct_done, &direct_cursor));
    assert_eq!(cursor.offset, done.bytes);
    assert!(!cursor.stream_id.is_empty());
    assert_eq!(over_grpc.frames, directly.frames);

    // Every call stated the protocol version and the store format the
    // node reads.
    let calls = server.log.calls();
    for method in ["ResolveRef", "Lease", "WatchRefs", "GetTrees", "GetBlobs", "GetSegments"] {
        assert!(calls.contains(&(method, true)), "{method} in {calls:?}");
    }
    assert!(calls.iter().all(|(_, stated)| *stated), "{calls:?}");
}

#[test]
fn a_fetcher_over_the_transport_ends_with_the_store_a_direct_one_has() {
    let fake = SynthServer::new("hr-fetch-grpc-fetcher");
    let (first, built_first) = fake.commit(1, &tree("first\n"));
    let (second, built_second) = fake.commit(2, &tree("second\n"));
    fake.upstream.set_piece_bytes(333);
    let server = TestServer::start(fake.upstream());
    let over_grpc =
        Node::new("hr-fetch-grpc-node", client(&server, 10_000), FetchConfig::default());
    let direct = Node::new("hr-fetch-grpc-direct", fake.upstream(), FetchConfig::default());
    for node in [&over_grpc, &direct] {
        // A closure delta, a miss with its neighbours, a prefetch, and a
        // delta of both kinds for the next commit.
        let ready = node.fetcher.ensure_snapshot(&first, None, far()).unwrap();
        assert_eq!((ready.net_requests, ready.trees_fetched), (2, 4));
        let want = built_first.want(first, "src/deep/a.rs");
        assert!(matches!(node.read(&want, 1), Ok(BlobOutcome::Unstored(_))));
        node.events.wait_for(hr_api::event::op::FETCH_BLOBS, 1);
        let report = node.fetcher.prefetch_blobs(&first, far()).unwrap();
        assert_eq!(report.net_requests, 1);
        let ready = node.fetcher.ensure_snapshot(&second, Some(&built_second.root), far()).unwrap();
        assert_eq!((ready.net_requests, ready.trees_fetched), (1, 1));
        let report = node.fetcher.prefetch_blobs(&second, far()).unwrap();
        assert_eq!((report.net_requests, report.blobs_fetched), (1, 1));
    }
    assert_eq!(over_grpc.trees.stats().records, direct.trees.stats().records);
    assert_eq!(over_grpc.blobs.stats().frames, direct.blobs.stats().frames);
    assert_eq!(over_grpc.roots.all(), direct.roots.all());
    for built in [&built_first, &built_second] {
        for (path, (id, _)) in &built.files {
            assert_eq!(over_grpc.content(id), direct.content(id), "{path}");
        }
    }
    assert_eq!(over_grpc.blobs.snapshot().verify(1).unwrap(), over_grpc.blobs.stats().frames);
    assert_eq!(over_grpc.trees.snapshot().verify().unwrap(), over_grpc.trees.stats().records);
}

#[test]
fn a_server_of_another_version_refuses_every_call_and_a_call_without_versions_is_refused() {
    let fake = SynthServer::new("hr-fetch-grpc-version");
    let (commit, built) = fake.commit(1, &tree("version\n"));
    let server = TestServer::start(fake.upstream());
    let grpc = client(&server, 10_000);
    fake.upstream.inject(Fault::StoreFormat(hr_store::FORMAT_VERSION + 1));

    let refused = |error: UpstreamError| {
        assert!(matches!(error, UpstreamError::Version(_)), "{error}");
        assert_eq!((error.kind(), error.code()), (ErrorKind::Unsupported, "upstream.version"));
    };
    let mut kept = Kept::default();
    refused(grpc.resolve(&RefQuery::default()).unwrap_err());
    refused(grpc.lease(&[commit], Duration::from_secs(1)).unwrap_err());
    refused(grpc.watch_refs(&[], 0, &mut |_| Flow::Stop).unwrap_err());
    refused(grpc.get_trees(&delta(&built, commit), &mut kept).unwrap_err());
    refused(grpc.get_blobs(&[built.id("README.md")], &mut kept).unwrap_err());
    let mut cursor = SegmentCursor::default();
    refused(
        grpc.get_segments(&delta(&built, commit), SegmentMode::Checkpoint, &mut cursor, &mut kept)
            .unwrap_err(),
    );
    assert!(kept.records.is_empty() && kept.frames.is_empty());

    // The process that receives records never resolves: its first call
    // is refused all the same, and nothing is stored.
    let node = Node::new("hr-fetch-grpc-version-node", grpc.clone(), FetchConfig::default());
    let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
    assert!(matches!(error, FetchError::Upstream(UpstreamError::Version(_))), "{error}");
    assert_eq!(node.trees.stats().records, 0);

    // The check is the server's: a client that states no version is
    // refused before anything is read. This is what makes the metadata
    // of the other tests more than decoration.
    fake.upstream.clear_faults();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let status = runtime.block_on(async {
        let channel = tonic::transport::Endpoint::from_shared(server.endpoint())
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut bare = hr_proto::v1::hyperrepo_client::HyperrepoClient::new(channel);
        bare.resolve_ref(hr_proto::v1::ResolveRefRequest::default()).await.unwrap_err()
    });
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert_eq!(status.metadata().get(hr_proto::META_REFUSED).unwrap(), hr_proto::REFUSED_VERSION);
    assert!(server.log.calls().contains(&("ResolveRef", false)));
}

#[test]
fn at_most_four_blob_streams_are_open_and_they_are_reused() {
    let fake = SynthServer::new("hr-fetch-grpc-streams");
    let (commit, built) = fake.commit(1, &flat(12, "stream"));
    let server = TestServer::start(fake.upstream());
    let grpc = client(&server, 10_000);
    let base = fake.upstream.request_count();

    // Eight batches at once, held at the server.
    fake.upstream.pause();
    let callers: Vec<_> = (0..8)
        .map(|number| {
            let grpc = grpc.clone();
            let id = lone(&built, commit, number).id;
            std::thread::spawn(move || {
                let mut kept = Kept::default();
                let done = grpc.get_blobs(&[id], &mut kept).unwrap();
                assert!(done.missing.is_empty());
                assert_eq!(hr_store::Frame::parse(&kept.frames).unwrap().id(), id);
            })
        })
        .collect();
    // Four reach the server. The other four wait for a stream on the
    // client: a fifth stream is never opened.
    assert!(fake.upstream.wait_for_requests(base + 4, FAR));
    fake.upstream.resume();
    for caller in callers {
        caller.join().unwrap();
    }
    assert_eq!(server.log.blob_streams_peak.load(Ordering::Relaxed), 4);
    assert_eq!(server.log.blob_streams_opened.load(Ordering::Relaxed), 4);
    assert_eq!(grpc.open_blob_streams(), 4);
    assert_eq!(fake.upstream.request_count(), base + 8);

    // Later batches reuse them.
    for number in 8..12 {
        let mut kept = Kept::default();
        grpc.get_blobs(&[lone(&built, commit, number).id], &mut kept).unwrap();
    }
    assert_eq!(server.log.blob_streams_opened.load(Ordering::Relaxed), 4);
}

#[test]
fn a_blob_stream_that_died_idle_is_replaced_and_the_batch_is_answered() {
    let fake = SynthServer::new("hr-fetch-grpc-idle");
    let (commit, built) = fake.commit(1, &flat(4, "idle"));
    let server = TestServer::start(fake.upstream());
    server.mischief.one_batch_per_stream.store(true, Ordering::Relaxed);
    let grpc = client(&server, 10_000);
    for number in 0..3 {
        let id = lone(&built, commit, number).id;
        let mut kept = Kept::default();
        let done = grpc.get_blobs(&[id], &mut kept).unwrap();
        assert!(done.missing.is_empty());
        assert_eq!(hr_store::Frame::parse(&kept.frames).unwrap().id(), id, "batch {number}");
    }
    // Each batch found the stream of the one before closed and opened
    // its own; the node never held more than one.
    assert_eq!(server.log.blob_streams_opened.load(Ordering::Relaxed), 3);
    assert_eq!(grpc.open_blob_streams(), 1);
}

#[test]
fn a_server_that_is_down_is_unavailable_and_one_that_is_silent_times_out() {
    // Nothing listens on the port of a server that was dropped.
    let fake = SynthServer::new("hr-fetch-grpc-down");
    let (commit, built) = fake.commit(1, &tree("down\n"));
    let server = TestServer::start(fake.upstream());
    let dead = ServerEndpoint {
        endpoint: server.endpoint(),
        connect_timeout_ms: 2_000,
        call_timeout_ms: 10_000,
    };
    drop(server);
    let grpc = Arc::new(GrpcUpstream::new(&dead, "fixture").unwrap());
    let error = grpc.resolve(&RefQuery::default()).unwrap_err();
    assert!(matches!(error, UpstreamError::Unavailable(_)), "{error}");
    assert_eq!((error.kind(), error.code()), (ErrorKind::Unavailable, "upstream.unavailable"));
    let mut kept = Kept::default();
    let error = grpc.get_blobs(&[built.id("README.md")], &mut kept).unwrap_err();
    assert!(matches!(error, UpstreamError::Unavailable(_)), "{error}");
    assert_eq!(grpc.open_blob_streams(), 0);
    // Through the fetcher a read fails closed, and nothing is stored.
    let node = Node::new("hr-fetch-grpc-down-node", grpc, FetchConfig::default());
    let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable);
    assert_eq!(node.roots.all(), []);

    // A server that accepts the call and says nothing: the bound of a
    // unary call, and the idle bound between two messages of a stream.
    let server = TestServer::start(fake.upstream());
    let grpc = client(&server, 150);
    fake.upstream.pause();
    let bound = Duration::from_millis(150);
    assert_eq!(grpc.resolve(&RefQuery::default()).unwrap_err(), UpstreamError::Timeout(bound));
    assert_eq!(
        grpc.get_trees(&delta(&built, commit), &mut kept).unwrap_err(),
        UpstreamError::Timeout(bound)
    );
    assert_eq!(
        grpc.get_blobs(&[built.id("README.md")], &mut kept).unwrap_err(),
        UpstreamError::Timeout(bound)
    );
    assert_eq!(grpc.open_blob_streams(), 0);
    assert!(kept.records.is_empty() && kept.frames.is_empty());
    fake.upstream.resume();
}

#[test]
fn a_stream_that_breaks_the_schema_ends_the_call_and_marks_nothing() {
    let fake = SynthServer::new("hr-fetch-grpc-schema");
    let (commit, built) = fake.commit(1, &tree("schema\n"));
    let server = TestServer::start(fake.upstream());
    let grpc = client(&server, 10_000);
    let node = Node::new("hr-fetch-grpc-schema-node", grpc.clone(), FetchConfig::default());

    // A tree stream that ends without its final message is incomplete.
    server.mischief.no_trees_done.store(true, Ordering::Relaxed);
    let mut kept = Kept::default();
    let error = grpc.get_trees(&delta(&built, commit), &mut kept).unwrap_err();
    assert!(
        matches!(&error, UpstreamError::Unavailable(m) if m.contains("final message")),
        "{error}"
    );
    assert_eq!(kept.records.len(), 4, "the records arrived, and still the call failed");
    let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable);
    assert_eq!((node.roots.all(), node.trees.stats().records), (vec![], 0));
    server.mischief.no_trees_done.store(false, Ordering::Relaxed);

    // A message with no part this build knows is an error, not skipped.
    server.mischief.partless_tree_chunk.store(true, Ordering::Relaxed);
    let error = node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap_err();
    assert!(matches!(error, FetchError::Upstream(UpstreamError::Malformed(_))), "{error}");
    assert_eq!((error.kind(), error.code()), (ErrorKind::Corrupt, "upstream.malformed"));
    assert_eq!((node.roots.all(), node.trees.stats().records), (vec![], 0));
    server.mischief.partless_tree_chunk.store(false, Ordering::Relaxed);

    // An ingest state this build does not know is not mountable.
    server.mischief.unknown_ingest_state.store(true, Ordering::Relaxed);
    let error = node.fetcher.ensure_snapshot(&commit, None, far()).unwrap_err();
    assert!(
        matches!(&error, FetchError::Refused { reason, .. } if reason.contains("does not know")),
        "{error}"
    );
    assert_eq!(node.roots.all(), []);
    server.mischief.unknown_ingest_state.store(false, Ordering::Relaxed);

    // A lease state this build does not know is not a grant.
    server.mischief.unknown_lease_state.store(true, Ordering::Relaxed);
    let grants = grpc.lease(&[commit], Duration::from_secs(60)).unwrap();
    assert_eq!((grants[0].commit, grants[0].kept_until_unix_secs), (commit, None));
    server.mischief.unknown_lease_state.store(false, Ordering::Relaxed);

    // With the schema kept, the same node fetches the commit.
    node.fetcher.ensure_snapshot(&commit, None, far()).unwrap();
    assert_eq!(node.trees.stats().records, 4);
}

#[test]
fn a_cut_segment_stream_is_resumed_and_a_refused_resume_starts_again_over_the_transport() {
    let fake = SynthServer::new("hr-fetch-grpc-resume");
    let (commit, built) = fake.commit(1, &tree("resume\n"));
    fake.upstream.set_piece_bytes(64);
    let whole = {
        let probe =
            Node::new("hr-fetch-grpc-resume-probe", fake.upstream(), FetchConfig::default());
        probe.fetcher.prefetch_blobs(&commit, far()).unwrap().wire_bytes
    };
    // The stream breaks, the resume is refused with the `stream`
    // trailer, a new transfer breaks, its resume is served.
    let cut = whole / 2 + 1;
    let scripted = Scripted::new(
        &fake.upstream,
        vec![
            vec![Fault::CutAfter(cut)],
            vec![Fault::SegmentsRewritten],
            vec![Fault::CutAfter(cut)],
            vec![],
        ],
    );
    let server = TestServer::start(scripted);
    let node =
        Node::new("hr-fetch-grpc-resume-node", client(&server, 10_000), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    let report = node.fetcher.prefetch_blobs(&commit, far()).unwrap();
    assert_eq!(report.net_requests, 4);
    // The bytes of the first transfer were received once more.
    assert_eq!(
        report,
        PrefetchReport { net_requests: 4, blobs_fetched: 6, wire_bytes: whole + cut }
    );
    for (path, (id, _)) in &built.files {
        assert!(node.blobs.contains(id), "{path}");
    }
    assert_eq!(node.blobs.snapshot().verify(1).unwrap(), node.blobs.stats().frames);
    let segment_calls =
        server.log.calls().iter().filter(|(method, _)| *method == "GetSegments").count();
    assert_eq!(segment_calls, 4);
}

// ----- The rules of a stream, against a server that breaks each -----

fn liar_client(liar: &LiarServer, call_timeout_ms: u64) -> Arc<GrpcUpstream> {
    let endpoint =
        ServerEndpoint { endpoint: liar.endpoint(), connect_timeout_ms: 2_000, call_timeout_ms };
    Arc::new(GrpcUpstream::new(&endpoint, "fixture").unwrap().with_node("node-under-test"))
}

fn any_request() -> DeltaRequest {
    DeltaRequest { root_tree: Oid::from_bytes([3; 20]), have_roots: vec![], commit: None }
}

/// One scripted `GetSegments` call from a new cursor.
fn segments_of(liar: &LiarServer, steps: Vec<Seg>) -> (Result<(), UpstreamError>, Kept) {
    liar.script.segments.lock().unwrap().push_back(steps);
    let grpc = liar_client(liar, 5_000);
    let (mut kept, mut cursor) = (Kept::default(), SegmentCursor::default());
    let result = grpc
        .get_segments(&any_request(), SegmentMode::Checkpoint, &mut cursor, &mut kept)
        .map(|_| ());
    (result, kept)
}

#[test]
fn a_blob_chunk_that_names_another_batch_is_malformed_and_its_bytes_are_not_taken() {
    let liar = LiarServer::start();
    liar.script.batch_id_shift.store(1, Ordering::Relaxed);
    *liar.script.blob_frames.lock().unwrap() = b"bytes of some other batch".to_vec();
    let grpc = liar_client(&liar, 5_000);
    let mut kept = Kept::default();
    let error = grpc.get_blobs(&[support::blob_id(b"x")], &mut kept).unwrap_err();
    assert!(matches!(&error, UpstreamError::Malformed(m) if m.contains("batch")), "{error}");
    assert!(kept.frames.is_empty());
    assert_eq!(grpc.open_blob_streams(), 0);
    // The same server with the right batch id is taken at its word.
    liar.script.batch_id_shift.store(0, Ordering::Relaxed);
    assert_eq!(grpc.get_blobs(&[support::blob_id(b"x")], &mut kept).unwrap().missing, []);
    assert_eq!(kept.frames, b"bytes of some other batch");
}

#[test]
fn a_segment_stream_keeps_the_rules_of_its_messages() {
    let liar = LiarServer::start();
    // The stream id: not empty, at most `MAX_STREAM_ID_BYTES`.
    for id in [Vec::new(), vec![b'x'; hr_proto::MAX_STREAM_ID_BYTES + 1]] {
        let len = id.len();
        let steps = vec![Seg::Begin(id), Seg::Frames(b"0123456789".to_vec()), Seg::Done(1, 10)];
        let (result, kept) = segments_of(&liar, steps);
        assert!(matches!(result, Err(UpstreamError::Malformed(_))), "id of {len}: {result:?}");
        assert!(kept.frames.is_empty(), "id of {len}");
    }
    let longest = vec![b'x'; hr_proto::MAX_STREAM_ID_BYTES];
    let steps = vec![Seg::Begin(longest), Seg::Frames(b"0123456789".to_vec()), Seg::Done(1, 10)];
    let (result, kept) = segments_of(&liar, steps);
    assert_eq!((result, kept.frames.as_slice()), (Ok(()), b"0123456789".as_slice()));

    // A chunk with no part this build knows is an error, not skipped.
    let steps = vec![
        Seg::Begin(b"A".to_vec()),
        Seg::Partless,
        Seg::Frames(b"0123456789".to_vec()),
        Seg::Done(1, 10),
    ];
    let (result, kept) = segments_of(&liar, steps);
    assert!(matches!(&result, Err(UpstreamError::Malformed(m)) if m.contains("no part")));
    assert!(kept.frames.is_empty());

    // Frames before the id, and the id twice.
    let steps = vec![Seg::Frames(b"0123456789".to_vec()), Seg::Done(1, 10)];
    let (result, kept) = segments_of(&liar, steps);
    assert!(matches!(result, Err(UpstreamError::Malformed(_))), "{result:?}");
    assert!(kept.frames.is_empty());
    let steps = vec![Seg::Begin(b"A".to_vec()), Seg::Begin(b"A".to_vec()), Seg::Done(0, 0)];
    let (result, _) = segments_of(&liar, steps);
    assert!(matches!(result, Err(UpstreamError::Malformed(_))), "{result:?}");
}

#[test]
fn a_resume_that_is_answered_by_another_stream_is_a_changed_stream() {
    let liar = LiarServer::start();
    {
        let mut segments = liar.script.segments.lock().unwrap();
        segments.push_back(vec![
            Seg::Begin(b"A".to_vec()),
            Seg::Frames(b"01234".to_vec()),
            Seg::Fail,
        ]);
        segments.push_back(vec![
            Seg::Begin(b"B".to_vec()),
            Seg::Frames(b"abcdefghij".to_vec()),
            Seg::Done(1, 10),
        ]);
    }
    let grpc = liar_client(&liar, 5_000);
    let (mut kept, mut cursor) = (Kept::default(), SegmentCursor::default());
    let first = grpc.get_segments(&any_request(), SegmentMode::Checkpoint, &mut cursor, &mut kept);
    assert!(matches!(first, Err(UpstreamError::Unavailable(_))), "{first:?}");
    assert_eq!(cursor, SegmentCursor { stream_id: b"A".to_vec(), offset: 5 });
    // The resume names stream A at offset 5; the answer begins stream
    // B. Its bytes do not continue the bytes held.
    let second = grpc.get_segments(&any_request(), SegmentMode::Checkpoint, &mut cursor, &mut kept);
    assert_eq!(second, Err(UpstreamError::StreamChanged));
    assert_eq!(kept.frames, b"01234");
    assert_eq!(
        *liar.script.segment_requests.lock().unwrap(),
        [(Vec::<u8>::new(), 0u64), (b"A".to_vec(), 5)]
    );
}

#[test]
fn a_resolve_answers_every_item_asked_and_a_commit_item_names_its_commit() {
    let liar = LiarServer::start();
    let grpc = liar_client(&liar, 5_000);
    let query = RefQuery { refs: vec![], commits: vec![commit_id(1)], ingest: true };
    for count in [0usize, 2] {
        liar.script.resolve_items.store(count, Ordering::Relaxed);
        let error = grpc.resolve(&query).unwrap_err();
        assert!(matches!(&error, UpstreamError::Malformed(m) if m.contains("items")), "{error}");
    }
    liar.script.resolve_items.store(1, Ordering::Relaxed);
    let items = grpc.resolve(&query).unwrap().items;
    assert_eq!((items.len(), items[0].commit), (1, Some(commit_id(1))));
    // An item of another commit is not an answer about this one.
    liar.script.resolve_other_commit.store(true, Ordering::Relaxed);
    let error = grpc.resolve(&query).unwrap_err();
    assert!(matches!(&error, UpstreamError::Malformed(m) if m.contains("commit")), "{error}");
}

#[test]
fn a_grant_for_another_commit_is_malformed() {
    let liar = LiarServer::start();
    let grpc = liar_client(&liar, 5_000);
    let error = grpc.lease(&[commit_id(1)], Duration::from_secs(60)).unwrap_err();
    assert!(
        matches!(&error, UpstreamError::Malformed(m) if m.contains("another commit")),
        "{error}"
    );
}

#[test]
fn a_segment_stream_and_a_watch_that_go_silent_time_out() {
    let liar = LiarServer::start();
    let bound = Duration::from_millis(200);
    let grpc = liar_client(&liar, 200);
    // The idle bound between two messages of a segment stream.
    liar.script
        .segments
        .lock()
        .unwrap()
        .push_back(vec![Seg::Begin(b"quiet".to_vec()), Seg::Silence(FAR)]);
    let (mut kept, mut cursor) = (Kept::default(), SegmentCursor::default());
    let started = Instant::now();
    let result = grpc.get_segments(&any_request(), SegmentMode::Checkpoint, &mut cursor, &mut kept);
    assert_eq!(result, Err(UpstreamError::Timeout(bound)));
    // And of a ref watch: a server that sends no event and no heartbeat.
    let result = grpc.watch_refs(&["refs/heads/*".to_owned()], 0, &mut |_| Flow::Stop);
    assert_eq!(result, Err(UpstreamError::Timeout(bound)));
    // Each ended at its bound, far before the server would have spoken.
    assert!(started.elapsed() < FAR / 4, "{:?}", started.elapsed());
}

/// What the liar needs to serve one honest closure delta of `built`:
/// its records, and the frame of its `.gitignore` as the aux piece.
fn honest_closure(fake: &SynthServer, built: &Built, liar: &LiarServer) {
    let mut kept = Kept::default();
    let request = DeltaRequest { root_tree: built.root, have_roots: vec![], commit: None };
    fake.upstream.get_trees(&request, &mut kept).unwrap();
    *liar.script.tree_records.lock().unwrap() = kept.records;
    let snapshot = fake.blobs.snapshot();
    *liar.script.aux_frame.lock().unwrap() =
        snapshot.frame(&built.id(".gitignore")).unwrap().as_bytes().to_vec();
}

/// Every wait has a deadline, over the real transport too: a tree
/// stream whose aux frames keep coming, and a segment stream whose
/// frames keep coming, each end at the caller's deadline.
#[test]
fn streams_that_keep_sending_end_at_the_deadline_over_the_transport() {
    let fake = SynthServer::new("hr-fetch-grpc-endless");
    let (commit, built) = fake.commit(1, &tree("endless\n"));
    let liar = LiarServer::start();
    honest_closure(&fake, &built, &liar);
    let node =
        Node::new("hr-fetch-grpc-endless-node", liar_client(&liar, 10_000), FetchConfig::default());
    let long = Duration::from_secs(3);
    let limit = Duration::from_millis(1500);

    *liar.script.aux_for.lock().unwrap() = long;
    let started = Instant::now();
    let error = node
        .fetcher
        .ensure_snapshot(&commit, Some(&built.root), started + Duration::from_millis(300))
        .unwrap_err();
    assert!(matches!(error, FetchError::Timeout { .. }), "{error}");
    assert!(started.elapsed() < limit, "the tree stream ended after {:?}", started.elapsed());
    assert_eq!((node.roots.all(), node.trees.stats().records), (vec![], 0));

    // Without the endless aux part the closure is taken.
    *liar.script.aux_for.lock().unwrap() = Duration::ZERO;
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();

    let frame = liar.script.aux_frame.lock().unwrap().clone();
    liar.script.segments.lock().unwrap().push_back(vec![
        Seg::Begin(b"endless".to_vec()),
        Seg::Repeat(frame, long),
        Seg::Done(0, 0),
    ]);
    let started = Instant::now();
    let error =
        node.fetcher.prefetch_blobs(&commit, started + Duration::from_millis(300)).unwrap_err();
    assert!(matches!(error, FetchError::Timeout { .. }), "{error}");
    assert!(started.elapsed() < limit, "the segment stream ended after {:?}", started.elapsed());
}

/// The deadline of `ensure_snapshot` bounds the wait for the next
/// message of the tree stream, not only what a message carries: tree
/// chunks with no record, and a silence shorter than the transport's
/// idle bound before the final message, each end at the deadline.
#[test]
fn a_tree_stream_that_carries_nothing_or_goes_silent_ends_at_the_deadline() {
    let fake = SynthServer::new("hr-fetch-grpc-nothing");
    let (commit, built) = fake.commit(1, &tree("nothing\n"));
    let long = Duration::from_secs(3);
    let limit = Duration::from_millis(1500);
    for case in ["empty tree chunks", "silence"] {
        let liar = LiarServer::start();
        honest_closure(&fake, &built, &liar);
        if case == "silence" {
            *liar.script.tree_silence.lock().unwrap() = long;
        } else {
            *liar.script.empty_trees_for.lock().unwrap() = long;
        }
        let node = Node::new(
            "hr-fetch-grpc-nothing-node",
            liar_client(&liar, 10_000),
            FetchConfig::default(),
        );
        let started = Instant::now();
        let error = node
            .fetcher
            .ensure_snapshot(&commit, Some(&built.root), started + Duration::from_millis(300))
            .unwrap_err();
        assert!(matches!(error, FetchError::Timeout { .. }), "{case}: {error}");
        assert!(started.elapsed() < limit, "{case}: ended after {:?}", started.elapsed());
        assert_eq!((node.roots.all(), node.trees.stats().records), (vec![], 0), "{case}");
    }
}

/// The same for the segment stream of a prefetch: a server that names
/// its stream and then says nothing ends at the caller's deadline, not
/// when the server speaks again.
#[test]
fn a_segment_stream_that_goes_silent_ends_at_the_deadline() {
    let fake = SynthServer::new("hr-fetch-grpc-quiet-segments");
    let (commit, built) = fake.commit(1, &tree("quiet\n"));
    let liar = LiarServer::start();
    honest_closure(&fake, &built, &liar);
    let node = Node::new(
        "hr-fetch-grpc-quiet-segments-node",
        liar_client(&liar, 10_000),
        FetchConfig::default(),
    );
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    liar.script.segments.lock().unwrap().push_back(vec![
        Seg::Begin(b"quiet".to_vec()),
        Seg::Silence(Duration::from_secs(3)),
        Seg::Done(0, 0),
    ]);
    let started = Instant::now();
    let error =
        node.fetcher.prefetch_blobs(&commit, started + Duration::from_millis(300)).unwrap_err();
    assert!(matches!(error, FetchError::Timeout { .. }), "{error}");
    assert!(started.elapsed() < Duration::from_millis(1500), "{:?}", started.elapsed());
    assert_eq!(liar.script.segment_requests.lock().unwrap().len(), 1);
}

/// A message that carries nothing is no sign of life: it gives a
/// stream no more time. A blob batch answered with chunks that hold no
/// frame and are not the last, and a segment stream of empty pieces,
/// each end at the transport's idle bound, so that such a server
/// cannot hold a transfer of the fetcher for as long as it likes.
#[test]
fn messages_that_carry_nothing_do_not_keep_a_stream_alive() {
    let liar = LiarServer::start();
    let bound = Duration::from_millis(300);
    let long = Duration::from_secs(3);
    let grpc = liar_client(&liar, 300);
    *liar.script.empty_blob_chunks_for.lock().unwrap() = long;
    let mut kept = Kept::default();
    let started = Instant::now();
    let result = grpc.get_blobs(&[ContentId::Blob(Oid::from_bytes([5; 20]))], &mut kept);
    assert_eq!(result, Err(UpstreamError::Timeout(bound)));
    assert!(started.elapsed() < long / 2, "the batch ended after {:?}", started.elapsed());
    assert_eq!(liar.script.blob_batches.load(Ordering::Relaxed), 1);
    // The stream of a batch that timed out is closed, not reused.
    assert_eq!(grpc.open_blob_streams(), 0);

    liar.script.segments.lock().unwrap().push_back(vec![
        Seg::Begin(b"empty".to_vec()),
        Seg::Repeat(Vec::new(), long),
        Seg::Done(0, 0),
    ]);
    let (mut kept, mut cursor) = (Kept::default(), SegmentCursor::default());
    let started = Instant::now();
    let result = grpc.get_segments(&any_request(), SegmentMode::Checkpoint, &mut cursor, &mut kept);
    assert_eq!(result, Err(UpstreamError::Timeout(bound)));
    assert!(started.elapsed() < long / 2, "the stream ended after {:?}", started.elapsed());
}
