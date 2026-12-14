//! Segment streams: the bulk prefetch of a commit, its have roots, its
//! resume and restart, and its faults.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hr_api::config::FetchConfig;
use hr_api::event::{Outcome, op};
use hr_common::Counter;
use hr_common::error::{Classify, ErrorKind};
use hr_core::Oid;
use hr_fetch::fake::{Call, Fault};
use hr_fetch::fetcher::{BlobOutcome, FetchError, Fetcher, PrefetchReport, SEGMENT_CALLS};
use hr_fetch::upstream::{
    DeltaRequest, FrameSink, Rejected, SegmentCursor, SegmentMode, SegmentsDone,
};
use hr_fetch::{FakeUpstream, Upstream, UpstreamError};
use support::{
    Built, Entry, FAR, FORGED_HOLDS, FORGED_NAMES, Hooked, Node, Scripted, Signal, SynthServer,
    answer, commit_id, content_read, dir, far, file, forged_frame, wait_idle,
};

/// Text that does not compress to nothing, so that frames have a size
/// worth cutting.
fn noise(seed: u64, len: usize) -> String {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(b'a' + (state % 26) as u8)
        })
        .collect()
}

/// A tree whose files differ from version to version in two places.
fn tree(version: u64) -> Entry {
    dir(vec![
        ("README.md", file(&noise(version, 300))),
        (
            "src",
            dir(vec![
                ("lib.rs", file(&noise(100, 700))),
                ("main.rs", file(&noise(200 + version, 500))),
                (
                    "deep",
                    dir(vec![("a.rs", file(&noise(300, 900))), ("b.rs", file(&noise(301, 40)))]),
                ),
            ]),
        ),
        ("docs", dir(vec![("guide.md", file(&noise(400, 1200)))])),
    ])
}

fn segment_calls(upstream: &FakeUpstream) -> Vec<(DeltaRequest, SegmentMode, SegmentCursor)> {
    upstream
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::GetSegments(request, mode, cursor) => Some((request, mode, cursor)),
            _ => None,
        })
        .collect()
}

fn assert_all_present(node: &Node, built: &Built) {
    for (path, (id, _)) in &built.files {
        assert!(node.blobs.contains(id), "{path} is absent");
    }
    assert_eq!(node.blobs.snapshot().verify(1).unwrap(), node.blobs.stats().frames);
}

#[test]
fn a_cold_prefetch_is_a_resolve_a_closure_delta_and_one_checkpoint_stream() {
    let server = SynthServer::new("hr-fetch-prefetch-cold");
    let (commit, built) = server.commit(1, &tree(1));
    let node = Node::new("hr-fetch-prefetch-cold-node", server.upstream(), FetchConfig::default());

    let report = node.fetcher.prefetch_blobs(&commit, far()).unwrap();
    assert_eq!((report.net_requests, report.blobs_fetched), (3, 6));
    assert!(report.wire_bytes > 0);
    let calls = server.upstream.calls();
    assert!(matches!(calls[0], Call::Resolve(_)));
    assert!(matches!(calls[1], Call::GetTrees(_)));
    assert_eq!(
        calls[2],
        Call::GetSegments(
            DeltaRequest { root_tree: built.root, have_roots: vec![], commit: Some(commit) },
            SegmentMode::Checkpoint,
            SegmentCursor::default(),
        )
    );
    assert_all_present(&node, &built);
    assert_eq!(node.counters.get(Counter::FetchRequests), 3);
    assert_eq!(node.counters.get(Counter::FetchSegmentCalls), 1);
    assert_eq!(node.counters.get(Counter::FetchSegmentWireBytes), report.wire_bytes);
    assert_eq!(node.counters.get(Counter::FetchBlobs), 6);
    let event = &node.events.of(op::FETCH_SEGMENTS)[0];
    assert_eq!(event.outcome, Outcome::Ok);
    assert_eq!(event.fields["reason"], "prefetch");
    assert_eq!(event.counters["fetch.requests"], 1);

    // A commit that is present costs nothing.
    assert_eq!(node.fetcher.prefetch_blobs(&commit, far()).unwrap(), PrefetchReport::default());
    assert_eq!(server.upstream.request_count(), 3);
    // Every read of it is a hit.
    assert_eq!(node.read(&built.want(commit, "src/deep/a.rs"), 1).unwrap(), BlobOutcome::Stored);
    assert_eq!(server.upstream.request_count(), 3);
}

#[test]
fn a_later_commit_is_a_delta_against_the_roots_whose_blobs_are_all_here() {
    let server = SynthServer::new("hr-fetch-prefetch-delta");
    let (first, built_first) = server.commit(1, &tree(1));
    let (second, built_second) = server.commit(2, &tree(2));
    let (third, built_third) = server.commit(3, &tree(3));
    let node = Node::new("hr-fetch-prefetch-delta-node", server.upstream(), FetchConfig::default());
    node.fetcher.prefetch_blobs(&first, far()).unwrap();
    // The second commit has its trees on the node and not its blobs.
    node.fetcher.ensure_snapshot(&second, Some(&built_second.root), far()).unwrap();
    node.fetcher.ensure_snapshot(&third, Some(&built_third.root), far()).unwrap();

    // Only a root below which every blob is present may be a have root:
    // the server leaves out what a have root reaches.
    let report = node.fetcher.prefetch_blobs(&third, far()).unwrap();
    assert_eq!((report.net_requests, report.blobs_fetched), (1, 2));
    let calls = segment_calls(&server.upstream);
    assert_eq!(calls[1].0.have_roots, [built_first.root]);
    assert_eq!(calls[1].1, SegmentMode::Delta);
    assert_all_present(&node, &built_third);
    assert!(!node.blobs.contains(&built_second.id("README.md")));

    // Now the third root is complete as well, and is named first.
    let report = node.fetcher.prefetch_blobs(&second, far()).unwrap();
    assert_eq!((report.net_requests, report.blobs_fetched), (1, 2));
    assert_eq!(
        segment_calls(&server.upstream)[2].0.have_roots,
        [built_third.root, built_first.root]
    );
    assert_all_present(&node, &built_second);
}

#[test]
fn a_broken_stream_is_resumed_where_it_stopped() {
    let server = SynthServer::new("hr-fetch-prefetch-resume");
    let (commit, built) = server.commit(1, &tree(1));
    // The length of the stream, from a transfer that is not disturbed.
    let whole = {
        let probe =
            Node::new("hr-fetch-prefetch-resume-probe", server.upstream(), FetchConfig::default());
        probe.fetcher.prefetch_blobs(&commit, far()).unwrap().wire_bytes
    };
    let node =
        Node::new("hr-fetch-prefetch-resume-node", server.upstream(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    let before = segment_calls(&server.upstream).len();

    // Every call carries a third of the stream and a little, then
    // breaks: three calls bring all of it.
    let cut = whole / 3 + 1;
    server.upstream.set_piece_bytes(64);
    server.upstream.inject(Fault::CutAfter(cut));
    let report = node.fetcher.prefetch_blobs(&commit, far()).unwrap();
    assert_eq!(report, PrefetchReport { net_requests: 3, blobs_fetched: 6, wire_bytes: whole });
    let calls = segment_calls(&server.upstream).split_off(before);
    let id = calls[1].2.stream_id.clone();
    assert!(!id.is_empty());
    assert_eq!(
        calls.iter().map(|(_, _, cursor)| cursor.clone()).collect::<Vec<_>>(),
        [
            SegmentCursor::default(),
            SegmentCursor { stream_id: id.clone(), offset: cut },
            SegmentCursor { stream_id: id, offset: 2 * cut },
        ]
    );
    assert_all_present(&node, &built);
    assert_eq!(node.counters.get(Counter::FetchSegmentCalls), 3);
    assert_eq!(node.counters.get(Counter::FetchSegmentWireBytes), whole);
}

#[test]
fn a_stream_that_keeps_breaking_fails_after_a_bounded_number_of_calls_and_keeps_what_verified() {
    let server = SynthServer::new("hr-fetch-prefetch-bounded");
    let (commit, built) = server.commit(1, &tree(1));
    let node =
        Node::new("hr-fetch-prefetch-bounded-node", server.upstream(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    server.upstream.set_piece_bytes(64);
    server.upstream.inject(Fault::CutAfter(400));
    let error = node.fetcher.prefetch_blobs(&commit, far()).unwrap_err();
    assert!(matches!(error, FetchError::Upstream(UpstreamError::Unavailable(_))), "{error}");
    assert_eq!(error.kind(), ErrorKind::Unavailable);
    assert_eq!(segment_calls(&server.upstream).len() as u64, SEGMENT_CALLS);
    assert_eq!(node.events.of(op::FETCH_SEGMENTS)[0].outcome, Outcome::Error);
    // What arrived whole in 1,600 bytes was verified and stored; the
    // commit is not present, and nothing says it is.
    let held = built.files.values().filter(|(id, _)| node.blobs.contains(id)).count();
    assert!((1..built.files.len()).contains(&held), "{held} blobs held");
    assert_eq!(node.blobs.snapshot().verify(1).unwrap(), node.blobs.stats().frames);

    // The caller tries again and the rest arrives.
    server.upstream.clear_faults();
    let report = node.fetcher.prefetch_blobs(&commit, far()).unwrap();
    assert_eq!(report.net_requests, 1);
    assert_eq!(report.blobs_fetched, (built.files.len() - held) as u64);
    assert_all_present(&node, &built);
}

#[test]
fn a_stream_the_server_rewrote_is_started_again_from_its_first_byte() {
    let server = SynthServer::new("hr-fetch-prefetch-rewritten");
    let (commit, built) = server.commit(1, &tree(1));
    server.upstream.set_piece_bytes(64);
    let scripted = Scripted::new(
        &server.upstream,
        vec![vec![Fault::CutAfter(1000)], vec![Fault::SegmentsRewritten], vec![]],
    );
    let node = Node::new("hr-fetch-prefetch-rewritten-node", scripted, FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();

    let report = node.fetcher.prefetch_blobs(&commit, far()).unwrap();
    assert_eq!(report.net_requests, 3);
    let cursors: Vec<SegmentCursor> =
        segment_calls(&server.upstream).into_iter().map(|(_, _, cursor)| cursor).collect();
    // The break, the resume the server refuses, and a new transfer that
    // names no stream.
    assert_eq!(cursors[0], SegmentCursor::default());
    assert_eq!(cursors[1].offset, 1000);
    assert!(!cursors[1].stream_id.is_empty());
    assert_eq!(cursors[2], SegmentCursor::default());
    assert_all_present(&node, &built);
    // The partial frame held from the first transfer was dropped, not
    // glued to the second: every stored frame verifies.
    assert_eq!(report.blobs_fetched, 6);
}

#[test]
fn a_blob_the_stream_lacks_or_damages_fails_the_prefetch_closed() {
    let server = SynthServer::new("hr-fetch-prefetch-faults");
    let (commit, built) = server.commit(1, &tree(1));
    let lost = built.id("src/lib.rs");

    let node =
        Node::new("hr-fetch-prefetch-missing-node", server.upstream(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    server.upstream.inject(Fault::MissingBlob(lost));
    let error = node.fetcher.prefetch_blobs(&commit, far()).unwrap_err();
    assert!(
        matches!(&error, FetchError::NotOnServer { what } if what.starts_with("1 blobs")),
        "{error}"
    );
    assert_eq!((error.kind(), error.code()), (ErrorKind::Missing, "fetch.not_on_server"));
    // The others arrived; the commit is not reported present.
    for (path, (id, _)) in &built.files {
        assert_eq!(node.blobs.contains(id), *id != lost, "{path}");
    }

    let node =
        Node::new("hr-fetch-prefetch-corrupt-node", server.upstream(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    server.upstream.clear_faults();
    server.upstream.inject(Fault::CorruptBlob(lost));
    let before = segment_calls(&server.upstream).len();
    let error = node.fetcher.prefetch_blobs(&commit, far()).unwrap_err();
    assert!(matches!(error, FetchError::Corrupt(_)), "{error}");
    assert_eq!(error.kind(), ErrorKind::Corrupt);
    // Damage is not a broken stream: it is not resumed.
    assert_eq!(segment_calls(&server.upstream).len(), before + 1);
    assert!(!node.blobs.contains(&lost));
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 1);
    assert_eq!(node.blobs.snapshot().verify(1).unwrap(), node.blobs.stats().frames);

    server.upstream.clear_faults();
    node.fetcher.prefetch_blobs(&commit, far()).unwrap();
    assert_all_present(&node, &built);
}

#[test]
fn a_prefetch_of_an_unknown_commit_or_past_its_deadline_fails_with_its_reason() {
    let server = SynthServer::new("hr-fetch-prefetch-unknown");
    let (commit, built) = server.commit(1, &tree(1));
    let node =
        Node::new("hr-fetch-prefetch-unknown-node", server.upstream(), FetchConfig::default());
    let error = node.fetcher.prefetch_blobs(&commit_id(9), far()).unwrap_err();
    assert!(matches!(error, FetchError::NotOnServer { .. }), "{error}");
    assert_eq!(server.upstream.request_count(), 1);

    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    server.upstream.inject(Fault::Delay(Duration::from_millis(30)));
    let deadline = Instant::now() + Duration::from_millis(5);
    let error = node.fetcher.prefetch_blobs(&commit, deadline).unwrap_err();
    assert!(matches!(&error, FetchError::Timeout { what } if what.contains("blobs")), "{error}");
    assert_eq!(node.blobs.stats().frames, 0);
}

#[test]
fn a_miss_goes_out_while_a_prefetch_stream_is_in_flight() {
    let server = SynthServer::new("hr-fetch-prefetch-priority");
    let (commit, built) = server.commit(1, &tree(1));
    let node = Arc::new(Node::new(
        "hr-fetch-prefetch-priority-node",
        server.upstream(),
        FetchConfig::default(),
    ));
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    let base = server.upstream.request_count();
    server.upstream.pause();
    let prefetch = {
        let node = node.clone();
        std::thread::spawn(move || node.fetcher.prefetch_blobs(&commit, far()))
    };
    assert!(server.upstream.wait_for_requests(base + 1, FAR));
    assert_eq!(node.fetcher.roots_in_use(), [built.root]);
    // The stream is held at the server. A read misses: its batch is
    // sent at once, on a transfer the prefetch does not take.
    let want = built.want(commit, "docs/guide.md");
    let read = node.ask(&want, 1);
    assert!(server.upstream.wait_for_requests(base + 2, FAR));
    assert!(matches!(server.upstream.calls()[base + 1], Call::GetBlobs(_)));
    server.upstream.resume();
    assert!(answer(&read).is_ok());
    prefetch.join().unwrap().unwrap();
    // The READ is answered when its frame verifies; the store commit of
    // its batch follows on a worker (rule 6). `assert_all_present`
    // reads the store twice, so the batch must have ended first: its
    // event says so. Without this wait the commit could land between
    // the two readings, and the test failed about one run in ten.
    node.events.wait_for(op::FETCH_BLOBS, 1);
    assert_all_present(&node, &built);
    assert_eq!(node.fetcher.roots_in_use(), []);
}

/// Passes a frame stream on and keeps its bytes.
struct Recording<'a> {
    sink: &'a mut dyn FrameSink,
    bytes: Vec<u8>,
}

impl FrameSink for Recording<'_> {
    fn frames(&mut self, piece: &[u8]) -> Result<(), Rejected> {
        self.sink.frames(piece)?;
        self.bytes.extend_from_slice(piece);
        Ok(())
    }
}

/// A tree with the file whose id the forged frame names.
fn tree_with_the_forged_name() -> Entry {
    dir(vec![
        ("a.txt", file("alpha\n")),
        ("sub", dir(vec![("b.txt", file("beta\n"))])),
        ("wanted.txt", file(FORGED_NAMES)),
    ])
}

/// INV-VERIFIED-CONTENT on the path the fetcher itself takes after
/// `StreamChanged`: the stream starts again from its first byte and the
/// transfer keeps its uncommitted batch, so every frame arrives a second
/// time. The second copy of a frame is checked like the first before a
/// READ is answered with it.
#[test]
fn a_restarted_segment_stream_does_not_answer_a_read_with_unverified_bytes() {
    let forged = forged_frame();
    let server = SynthServer::new("hr-fetch-prefetch-restart-forged");
    let (commit, built) = server.commit(1, &tree_with_the_forged_name());
    let wanted = built.id("wanted.txt");
    let honest = server.blobs.snapshot().frame(&wanted).unwrap().as_bytes().to_vec();
    assert_eq!(honest.len(), forged.len());

    let hooked = Hooked::new(&server.upstream);
    let node = Arc::new(Node::new(
        "hr-fetch-prefetch-restart-forged-node",
        hooked.clone(),
        FetchConfig::default(),
    ));
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();

    // The miss batch of the READ is held at the server until the end,
    // so that only the stream can answer it.
    let blobs_entered = Signal::new();
    let blobs_release = Signal::new();
    hooked.on_blobs({
        let entered = blobs_entered.clone();
        let release = blobs_release.clone();
        move |inner, ids, sink| {
            entered.set();
            release.wait();
            inner.get_blobs(ids, sink)
        }
    });
    // Call 1: the honest stream, whole, but its final message is lost.
    // Call 2: the resume is refused, the server rewrote its segments.
    // Call 3: the rewritten stream: the stream of call 1 with the frame
    // of the wanted blob replaced by the forged one.
    let at_restart = Signal::new();
    let go = Signal::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let first_pass = Arc::new(Mutex::new(Vec::<u8>::new()));
    hooked.on_segments({
        let at_restart = at_restart.clone();
        let go = go.clone();
        let calls = calls.clone();
        let forged = forged.clone();
        move |inner, request, mode, cursor, sink| match calls.fetch_add(1, Ordering::SeqCst) {
            0 => {
                let mut recording = Recording { sink, bytes: Vec::new() };
                inner.get_segments(request, mode, cursor, &mut recording)?;
                *first_pass.lock().unwrap() = recording.bytes;
                Err(UpstreamError::Unavailable("the final message was lost".to_owned()))
            }
            1 => Err(UpstreamError::StreamChanged),
            _ => {
                let mut stream = first_pass.lock().unwrap().clone();
                let at = stream
                    .windows(honest.len())
                    .position(|window| window == honest)
                    .expect("the first pass carried the honest frame");
                stream[at..at + forged.len()].copy_from_slice(&forged);
                at_restart.set();
                go.wait();
                cursor.stream_id = b"rewritten".to_vec();
                for piece in stream.chunks(4096) {
                    sink.frames(piece).map_err(UpstreamError::Rejected)?;
                    cursor.offset += piece.len() as u64;
                }
                Ok(SegmentsDone { frames: 3, bytes: stream.len() as u64 })
            }
        }
    });

    let prefetch = {
        let node = node.clone();
        std::thread::spawn(move || node.fetcher.prefetch_blobs(&commit, far()))
    };
    at_restart.wait();
    // The first pass is in the transfer's uncommitted batch. A READ of
    // the wanted blob arrives now.
    assert!(!node.blobs.contains(&wanted));
    let read = node.ask(&built.want(commit, "wanted.txt"), 1);
    blobs_entered.wait();
    go.set();
    // The transfer ends at the forged frame, and so does the READ that
    // waited for the blob: it is told the frame was corrupt and never
    // sees its bytes.
    let error = prefetch.join().unwrap().unwrap_err();
    assert!(matches!(&error, FetchError::Corrupt(reason) if reason.contains("blob")), "{error}");
    let got = answer(&read);
    assert!(matches!(got, Err(FetchError::Corrupt(_))), "{got:?}");
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    blobs_release.set();
    wait_idle(&node);
    // What verified in the first pass stands, and a later READ gets it.
    assert_eq!(node.content(&wanted), FORGED_NAMES.as_bytes());
    let again = node.read(&built.want(commit, "wanted.txt"), 2);
    assert_eq!(content_read(&node, &wanted, &again), FORGED_NAMES.as_bytes());
}

/// The same check without a restart: a stream that carries the honest
/// frame of a blob and then a second frame under the same id with other
/// content. No READ is answered with the second.
#[test]
fn a_frame_a_segment_stream_repeats_is_verified_before_a_reader_gets_it() {
    let forged = forged_frame();
    let server = SynthServer::new("hr-fetch-prefetch-repeat");
    let (commit, built) = server.commit(1, &dir(vec![("wanted.txt", file(FORGED_NAMES))]));
    let wanted = built.id("wanted.txt");
    let honest = server.blobs.snapshot().frame(&wanted).unwrap().as_bytes().to_vec();
    let hooked = Hooked::new(&server.upstream);
    let node = Arc::new(Node::new(
        "hr-fetch-prefetch-repeat-node",
        hooked.clone(),
        FetchConfig::default(),
    ));
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    let batch_seen = Signal::new();
    let batch_release = Signal::new();
    hooked.on_blobs({
        let seen = batch_seen.clone();
        let release = batch_release.clone();
        move |_, _, _| {
            seen.set();
            release.wait();
            Err(UpstreamError::Unavailable("the batch was held and then failed".to_owned()))
        }
    });
    let first_sent = Signal::new();
    let go = Signal::new();
    hooked.on_segments({
        let first_sent = first_sent.clone();
        let go = go.clone();
        move |_, _, _, cursor, sink| {
            cursor.stream_id = b"repeats".to_vec();
            sink.frames(&honest).map_err(UpstreamError::Rejected)?;
            cursor.offset += honest.len() as u64;
            first_sent.set();
            go.wait();
            sink.frames(&forged).map_err(UpstreamError::Rejected)?;
            cursor.offset += forged.len() as u64;
            Ok(SegmentsDone { frames: 2, bytes: cursor.offset })
        }
    });
    let prefetch = {
        let node = node.clone();
        std::thread::spawn(move || node.fetcher.prefetch_blobs(&commit, far()))
    };
    // The honest frame is in the stream's uncommitted batch; a READ
    // misses the blob and its batch reaches the server.
    first_sent.wait();
    let read = node.ask(&built.want(commit, "wanted.txt"), 1);
    batch_seen.wait();
    go.set();
    let error = prefetch.join().unwrap().unwrap_err();
    assert!(matches!(error, FetchError::Corrupt(_)), "{error}");
    // The READ is told the frame was corrupt: it never sees the bytes.
    let got = answer(&read);
    assert!(matches!(got, Err(FetchError::Corrupt(_))), "{got:?}");
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 1);
    batch_release.set();
    wait_idle(&node);
    // What verified before the forged frame stands.
    assert_eq!(node.content(&wanted), FORGED_NAMES.as_bytes());
    assert_ne!(node.content(&wanted), FORGED_HOLDS.as_bytes());
}

fn noise_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[3]
        })
        .collect()
}

/// Changes the store cap while a segment stream runs: down after 8 MiB,
/// up again after 36 MiB.
struct Capped<'a> {
    sink: &'a mut dyn FrameSink,
    fetcher: Arc<Fetcher>,
    delivered: u64,
}

impl FrameSink for Capped<'_> {
    fn frames(&mut self, piece: &[u8]) -> Result<(), Rejected> {
        let before = self.delivered;
        self.delivered += piece.len() as u64;
        if before < 8 << 20 && self.delivered >= 8 << 20 {
            self.fetcher.set_store_limit(Some(1));
        }
        if before < 36 << 20 && self.delivered >= 36 << 20 {
            self.fetcher.set_store_limit(None);
        }
        self.sink.frames(piece)
    }
}

/// `prefetch_blobs` makes every blob of a commit present or fails. A
/// store that is at its cap for a part of the stream takes no frame in
/// that part, also when it is under its cap again when the stream ends.
#[test]
fn a_prefetch_that_reports_success_made_every_blob_present() {
    let server = SynthServer::new("hr-fetch-prefetch-cap");
    let files: Vec<(String, Entry)> = (0..40u64)
        .map(|number| (format!("f{number:02}.bin"), Entry::File(noise_bytes(number + 1, 1 << 20))))
        .collect();
    let (commit, built) = server.commit(1, &Entry::Dir(files));
    let hooked = Hooked::new(&server.upstream);
    let node =
        Arc::new(Node::new("hr-fetch-prefetch-cap-node", hooked.clone(), FetchConfig::default()));
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    // The hook holds the fetcher only for the first prefetch: a fetcher
    // that held itself would never be dropped.
    let fetcher_cell = Arc::new(Mutex::new(Some(node.fetcher.clone())));
    let delivered = Arc::new(Mutex::new(0u64));
    hooked.on_segments({
        let fetcher_cell = fetcher_cell.clone();
        let delivered = delivered.clone();
        move |inner, request, mode, cursor, sink| {
            let fetcher = fetcher_cell.lock().unwrap().clone().expect("the fetcher is set");
            let mut capped = Capped { sink, fetcher, delivered: 0 };
            let result = inner.get_segments(request, mode, cursor, &mut capped);
            *delivered.lock().unwrap() = capped.delivered;
            result
        }
    });
    let present =
        |node: &Node| built.files.values().filter(|(id, _)| node.blobs.contains(id)).count();
    let first = node.fetcher.prefetch_blobs(&commit, far());
    hooked.clear();
    *fetcher_cell.lock().unwrap() = None;
    // The stream was long enough to pass both changes of the cap.
    assert!(*delivered.lock().unwrap() >= 40 << 20);
    let error = first.expect_err("the store took no frame while it was at its cap");
    assert!(matches!(error, FetchError::StoreFull(_)), "{error}");
    assert_eq!(error.kind(), ErrorKind::Refused);
    let present_after_first = present(&node);
    assert!(present_after_first < built.files.len());
    assert_eq!(node.events.of(op::FETCH_SEGMENTS)[0].outcome, Outcome::Error);
    // With no cap the next prefetch brings the rest.
    let second = node.fetcher.prefetch_blobs(&commit, far()).unwrap();
    assert_eq!(
        usize::try_from(second.blobs_fetched).unwrap(),
        built.files.len() - present_after_first
    );
    assert_all_present(&node, &built);
}

/// The final message of a segment stream states how many frames the
/// stream carried. A stream that carried another number is not the
/// stream the server says it sent.
#[test]
fn a_segment_stream_that_states_another_number_of_frames_is_refused() {
    let server = SynthServer::new("hr-fetch-prefetch-frame-count");
    let (commit, built) = server.commit(1, &tree(1));
    let hooked = Hooked::new(&server.upstream);
    let node =
        Node::new("hr-fetch-prefetch-frame-count-node", hooked.clone(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    hooked.on_segments(|inner, request, mode, cursor, sink| {
        let done = inner.get_segments(request, mode, cursor, sink)?;
        Ok(SegmentsDone { frames: done.frames + 1, ..done })
    });
    let error = node.fetcher.prefetch_blobs(&commit, far()).unwrap_err();
    assert!(
        matches!(&error, FetchError::Corrupt(reason) if reason.contains("6 frames and states 7")),
        "{error}"
    );
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 1);
    // The honest count passes, also over a resume and a restart (the
    // tests above), and the frames that verified are stored.
    hooked.clear();
    assert_eq!(node.fetcher.prefetch_blobs(&commit, far()).unwrap(), PrefetchReport::default());
    assert_all_present(&node, &built);
}

/// Rule 5: a want ends at its own deadline. A READ that waits for the
/// segment stream of another caller's prefetch is not ended by that
/// caller's deadline: the commit's stream is started again for it.
#[test]
fn a_read_is_not_ended_by_the_deadline_of_another_callers_prefetch() {
    let server = SynthServer::new("hr-fetch-prefetch-deadline");
    let (commit, built) = server.commit(1, &tree(1));
    let hooked = Hooked::new(&server.upstream);
    let config = FetchConfig { bulk_after_batches: 1, ..FetchConfig::default() };
    let node = Arc::new(Node::new("hr-fetch-prefetch-deadline-node", hooked.clone(), config));
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    // The one miss batch the commit makes before it switches.
    assert!(node.read(&built.want(commit, "README.md"), 1).is_ok());
    node.events.wait_for(op::FETCH_BLOBS, 1);
    // An honest server that is slow to start a segment stream.
    let entered = Signal::new();
    hooked.on_segments({
        let entered = entered.clone();
        move |inner, request, mode, cursor, sink| {
            entered.set();
            std::thread::sleep(Duration::from_millis(500));
            inner.get_segments(request, mode, cursor, sink)
        }
    });
    let prefetch = {
        let node = node.clone();
        std::thread::spawn(move || {
            node.fetcher.prefetch_blobs(&commit, Instant::now() + Duration::from_millis(100))
        })
    };
    entered.wait();
    // The commit has switched: this READ waits for the stream that is
    // running, which is the prefetch's.
    let want = built.want(commit, "docs/guide.md");
    let read = node.ask(&want, 2);
    let error = prefetch.join().unwrap().unwrap_err();
    assert!(matches!(error, FetchError::Timeout { .. }), "{error}");
    let got = answer(&read);
    assert_eq!(content_read(&node, &want.id, &got), noise(400, 1200).as_bytes());
    wait_idle(&node);
    // The READ was served by a stream of its own, not by a miss batch.
    let calls = server.upstream.calls();
    assert_eq!(calls.iter().filter(|call| matches!(call, Call::GetBlobs(_))).count(), 1);
    assert_eq!(segment_calls(&server.upstream).len(), 2);
    assert_eq!(node.counters.get(Counter::FetchWaitTimeouts), 0);
    assert_all_present(&node, &built);
}

/// A prefetch that stored every frame made the commit present, also
/// when the store is at its cap once the frames are in it: the same
/// call again finds nothing to fetch and gives the same answer.
#[test]
fn a_prefetch_that_stored_every_frame_succeeds_at_a_cap_it_reached_itself() {
    let server = SynthServer::new("hr-fetch-prefetch-reached-cap");
    let (commit, built) = server.commit(1, &tree(1));
    let hooked = Hooked::new(&server.upstream);
    let node = Arc::new(Node::new(
        "hr-fetch-prefetch-reached-cap-node",
        hooked.clone(),
        FetchConfig::default(),
    ));
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    // The cap is set while the frames are in the stream's batch and not
    // in the store yet: one byte above what the stores hold then.
    hooked.on_segments({
        let node = Arc::downgrade(&node);
        move |inner, request, mode, cursor, sink| {
            let done = inner.get_segments(request, mode, cursor, sink)?;
            let node = node.upgrade().expect("the node lives as long as its prefetch");
            let held = node.blobs.stats().file_bytes + node.trees.stats().bytes;
            node.fetcher.set_store_limit(Some(held + 1));
            Ok(done)
        }
    });
    let report = node.fetcher.prefetch_blobs(&commit, far()).unwrap();
    assert_eq!(usize::try_from(report.blobs_fetched).unwrap(), built.files.len());
    assert_all_present(&node, &built);
    // The store is at its cap now, and the commit is present.
    let error = node.fetcher.ensure_snapshot(&commit_id(7), None, far()).unwrap_err();
    assert!(matches!(error, FetchError::StoreFull(_)), "{error}");
    assert_eq!(node.fetcher.prefetch_blobs(&commit, far()).unwrap(), PrefetchReport::default());
    assert_eq!(node.events.of(op::FETCH_SEGMENTS)[0].outcome, Outcome::Ok);
    assert_eq!(node.counters.get(Counter::FetchFailures), 1);
}

/// A store that refuses a write fails a segment transfer, which did
/// not make the commit present, and the transfer's event says why.
#[cfg(unix)]
#[test]
fn a_prefetch_into_a_store_that_refuses_writes_fails_and_says_why() {
    let server = SynthServer::new("hr-fetch-prefetch-refused");
    let (commit, built) = server.commit(1, &tree(1));
    let node =
        Node::new("hr-fetch-prefetch-refused-node", server.upstream(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    let Some(refusing) = support::refuse_blob_writes(&node) else { return };
    let error = node.fetcher.prefetch_blobs(&commit, far()).unwrap_err();
    drop(refusing);
    assert!(matches!(error, FetchError::Store(_)), "{error}");
    assert_eq!((error.kind(), error.code()), (ErrorKind::Internal, "fetch.store"));
    assert!(error.to_string().contains("store/blobs"), "{error}");
    assert_eq!(built.files.values().filter(|(id, _)| node.blobs.contains(id)).count(), 0);
    let event = &node.events.of(op::FETCH_SEGMENTS)[0];
    assert_eq!(event.outcome, Outcome::Error);
    assert_eq!(event.error.as_ref().unwrap().code, "fetch.store");
    assert!(!event.counters.contains_key("fetch.blob.count"));
}

/// A store failure beside another failure of a segment transfer is not
/// lost: the transfer fails with what the stream did, and its event
/// names the store's refusal in `store_error`.
#[cfg(unix)]
#[test]
fn a_store_failure_beside_a_broken_stream_is_in_the_event_of_the_transfer() {
    let server = SynthServer::new("hr-fetch-prefetch-refused-broken");
    let (commit, built) = server.commit(1, &tree(1));
    let node = Node::new(
        "hr-fetch-prefetch-refused-broken-node",
        server.upstream(),
        FetchConfig::default(),
    );
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    let Some(refusing) = support::refuse_blob_writes(&node) else { return };
    // Every call carries 400 bytes and breaks: the calls a transfer may
    // make do not bring the stream.
    let stream_bytes: u64 = {
        let blobs = server.blobs.snapshot();
        built.files.values().map(|(id, _)| blobs.frame(id).unwrap().as_bytes().len() as u64).sum()
    };
    assert!(stream_bytes > 400 * SEGMENT_CALLS, "{stream_bytes}");
    server.upstream.set_piece_bytes(64);
    server.upstream.inject(Fault::CutAfter(400));
    let error = node.fetcher.prefetch_blobs(&commit, far()).unwrap_err();
    drop(refusing);
    assert!(matches!(error, FetchError::Upstream(UpstreamError::Unavailable(_))), "{error}");
    assert_eq!(segment_calls(&server.upstream).len() as u64, SEGMENT_CALLS);
    let event = &node.events.of(op::FETCH_SEGMENTS)[0];
    assert_eq!(event.error.as_ref().unwrap().code, "upstream.unavailable");
    let named = event.fields["store_error"].as_str().unwrap();
    assert!(named.contains("store/blobs"), "{named}");
}

/// A segment stream is held to the bytes its final message states, and
/// one that ends inside a frame is refused, also when the frames and
/// bytes it states are the ones it carried.
#[test]
fn a_segment_stream_that_states_other_bytes_or_ends_inside_a_frame_is_refused() {
    let server = SynthServer::new("hr-fetch-prefetch-bytes");
    let (commit, built) = server.commit(1, &tree(1));
    let start_of_a_frame: Vec<u8> = {
        let blobs = server.blobs.snapshot();
        blobs.frame(&built.id("README.md")).unwrap().as_bytes()[..10].to_vec()
    };
    for case in ["one byte more", "inside a frame"] {
        let hooked = Hooked::new(&server.upstream);
        let node = Node::new(
            &format!("hr-fetch-prefetch-bytes-node-{}", case.len()),
            hooked.clone(),
            FetchConfig::default(),
        );
        node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
        let start_of_a_frame = start_of_a_frame.clone();
        hooked.on_segments(move |inner, request, mode, cursor, sink| {
            let done = inner.get_segments(request, mode, cursor, sink)?;
            if case == "one byte more" {
                return Ok(SegmentsDone { bytes: done.bytes + 1, ..done });
            }
            sink.frames(&start_of_a_frame)?;
            cursor.offset += start_of_a_frame.len() as u64;
            Ok(SegmentsDone { bytes: cursor.offset, ..done })
        });
        let error = node.fetcher.prefetch_blobs(&commit, far()).unwrap_err();
        assert!(
            matches!(&error, FetchError::Corrupt(reason) if reason.contains("ended at byte")),
            "{case}: {error}"
        );
        assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 1, "{case}");
        assert_eq!(node.events.of(op::FETCH_SEGMENTS)[0].outcome, Outcome::Error, "{case}");
    }
}

/// A segment stream names at most `MAX_HAVE_ROOTS` have roots, however
/// many complete roots the node holds every blob of.
#[test]
fn a_segment_stream_names_at_most_sixteen_have_roots() {
    let server = SynthServer::new("hr-fetch-prefetch-sixteen");
    let node =
        Node::new("hr-fetch-prefetch-sixteen-node", server.upstream(), FetchConfig::default());
    let commits: Vec<(Oid, Built)> = (0..19u16)
        .map(|number| {
            let tree = dir(vec![
                ("f", file(&format!("version {number}\n"))),
                ("d", dir(vec![("g", file("the same in every commit\n"))])),
            ]);
            server.commit(number, &tree)
        })
        .collect();
    // The oldest commit has its trees on the node and not its blobs;
    // the eighteen after it are present.
    node.fetcher.ensure_snapshot(&commits[0].0, Some(&commits[0].1.root), far()).unwrap();
    for (commit, _) in &commits[1..] {
        node.fetcher.prefetch_blobs(commit, far()).unwrap();
    }
    node.fetcher.prefetch_blobs(&commits[0].0, far()).unwrap();
    let named: Vec<usize> = segment_calls(&server.upstream)
        .iter()
        .map(|(request, _, _)| request.have_roots.len())
        .collect();
    assert_eq!(named.last(), Some(&hr_proto::MAX_HAVE_ROOTS));
    assert_eq!(named.iter().max(), Some(&hr_proto::MAX_HAVE_ROOTS));
    assert_all_present(&node, &commits[0].1);
}
