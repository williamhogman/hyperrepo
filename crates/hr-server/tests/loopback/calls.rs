//! Each call once, the version check, and what a malformed request gets.

use std::time::{Duration, Instant};

use hr_api::event::op;
use hr_common::Counter;
use hr_core::{ContentId, Oid, Sha256};
use hr_proto::v1::{
    BlobBatch, GetSegmentsRequest, GetTreesRequest, IngestState, LeaseRequest, LeaseState,
    ResolveRefRequest, SegmentMode, WatchRefsRequest,
};
use tonic::codegen::tokio_stream;
use tonic::metadata::MetadataValue;
use tonic::{Code, Request, Status};

use crate::support::{REPOSITORY, Rig, decode_frames, oid_of, versioned};

fn refused_for(status: &Status) -> Option<&str> {
    status.metadata().get(hr_proto::META_REFUSED).and_then(|value| value.to_str().ok())
}

#[test]
fn resolve_ref_answers_refs_then_commits_and_ingests_on_request() {
    let rig = Rig::new(11, 24, 4);
    let running = rig.start(&["refs/heads/main"]);
    assert_eq!(running.poll(), 1, "main is published once it is ingested");
    let up = &rig.upstream;
    let main = up.rev("main");
    let oldest = up.first_parents("main")[0];
    let absent = Oid::from_bytes([0xab; 20]);

    // Without `ingest` the call only resolves.
    let answer = running.resolve(
        &["refs/heads/main", "refs/heads/feature/clean", "refs/heads/none", "refs/tags/v0.2"],
        &[oldest, absent],
        false,
    );
    let server = answer.server.unwrap();
    assert_eq!(server.protocol_version, hr_proto::PROTOCOL_VERSION);
    assert_eq!(server.store_format_version, hr_store::FORMAT_VERSION);
    assert_eq!(server.mirror_url, rig.state_dir().join("mirror.git").to_string_lossy());
    let items = answer.items;
    assert_eq!(items.len(), 6);
    assert_eq!(items[0].r#ref, "refs/heads/main");
    assert_eq!(oid_of(&items[0].commit), main);
    assert_eq!(oid_of(&items[0].root_tree), up.tree_of(&main));
    assert_eq!(items[0].state, IngestState::Ingested as i32);
    assert_eq!(items[1].r#ref, "refs/heads/feature/clean");
    assert_eq!(oid_of(&items[1].commit), up.rev("feature/clean"));
    assert_eq!(items[1].state, IngestState::Pending as i32);
    assert!(items[1].root_tree.is_empty());
    assert_eq!(items[2].r#ref, "refs/heads/none");
    assert_eq!(items[2].state, IngestState::Unknown as i32);
    assert!(items[2].commit.is_empty());
    // An annotated tag resolves to the commit it tags.
    assert_eq!(oid_of(&items[3].commit), up.rev("v0.2"));
    assert_ne!(up.git(&["rev-parse", "v0.2"]), up.rev("v0.2").to_string());
    assert_eq!((items[4].r#ref.as_str(), oid_of(&items[4].commit)), ("", oldest));
    assert_eq!(items[4].state, IngestState::Pending as i32);
    assert_eq!(oid_of(&items[5].commit), absent);
    assert_eq!(items[5].state, IngestState::Unknown as i32);
    let counters = running.server().counters();
    assert_eq!(counters.get(Counter::ServerIngestCommits), 1, "resolving ingests nothing");
    assert_eq!(counters.get(Counter::ServerMirrorFetches), 1);

    // With `ingest` every known item is ingested before the answer.
    let answer = running.resolve(&["refs/heads/feature/clean"], &[oldest, absent], true);
    let clean = up.rev("feature/clean");
    assert_eq!(answer.items[0].state, IngestState::Ingested as i32);
    assert_eq!(oid_of(&answer.items[0].root_tree), up.tree_of(&clean));
    assert_eq!(answer.items[1].state, IngestState::Ingested as i32);
    assert_eq!(oid_of(&answer.items[1].root_tree), up.tree_of(&oldest));
    assert_eq!(answer.items[2].state, IngestState::Unknown as i32);
    assert_eq!(counters.get(Counter::ServerIngestCommits), 3);
    // The unknown commit cost one fetch-through.
    assert_eq!(counters.get(Counter::ServerMirrorFetches), 2);
    assert_eq!(counters.get(Counter::ServerResolveCalls), 2);
}

#[test]
fn a_name_the_mirror_lacks_is_fetched_through_once_per_call() {
    let rig = Rig::new(12, 16, 3);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let up = &rig.upstream;
    // Upstream gains two branches the mirror has not seen.
    up.git(&["checkout", "-q", "-b", "topic/one"]);
    let one = up.commit_file("topic/one.txt", b"one\n", "topic one");
    up.git(&["checkout", "-q", "-b", "topic/two", "main"]);
    let two = up.commit_file("topic/two.txt", b"two\n", "topic two");
    up.git(&["checkout", "-q", "main"]);
    let counters = running.server().counters();
    let fetches = counters.get(Counter::ServerMirrorFetches);

    let cold = running.resolve(&["refs/heads/topic/one"], &[two], false);
    assert_eq!(cold.items[0].state, IngestState::Unknown as i32);
    assert_eq!(cold.items[1].state, IngestState::Unknown as i32);
    assert_eq!(counters.get(Counter::ServerMirrorFetches), fetches, "no ingest, no fetch");

    let warm = running.resolve(&["refs/heads/topic/one", "refs/heads/topic/none"], &[two], true);
    assert_eq!(warm.items[0].state, IngestState::Ingested as i32);
    assert_eq!(oid_of(&warm.items[0].commit), one);
    assert_eq!(oid_of(&warm.items[0].root_tree), up.tree_of(&one));
    assert_eq!(warm.items[1].state, IngestState::Unknown as i32);
    assert_eq!(warm.items[2].state, IngestState::Ingested as i32);
    assert_eq!(oid_of(&warm.items[2].root_tree), up.tree_of(&two));
    assert_eq!(
        counters.get(Counter::ServerMirrorFetches),
        fetches + 1,
        "three names the mirror lacked cost one fetch"
    );
    // One `mirror.upkeep` event per fetch, exactly.
    assert_eq!(
        rig.events_of(op::MIRROR_UPKEEP).len() as u64,
        counters.get(Counter::ServerMirrorFetches)
    );
}

#[test]
fn a_call_without_this_builds_versions_is_refused_before_anything_else() {
    let rig = Rig::new(13, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let root = rig.upstream.tree_of(&rig.upstream.rev("main"));
    let mut client = running.client();
    // No metadata, another protocol, another store format.
    let stale = |protocol: Option<u32>, format: Option<u32>| {
        move |request: &mut tonic::metadata::MetadataMap| {
            if let Some(protocol) = protocol {
                request.insert(hr_proto::META_PROTOCOL_VERSION, MetadataValue::from(protocol));
            }
            if let Some(format) = format {
                request.insert(hr_proto::META_ACCEPT_STORE_FORMAT, MetadataValue::from(format));
            }
        }
    };
    let ours = (hr_proto::PROTOCOL_VERSION, hr_store::FORMAT_VERSION);
    for (protocol, format) in
        [(None, None), (Some(ours.0 + 1), Some(ours.1)), (Some(ours.0), Some(ours.1 + 1))]
    {
        let mark = stale(protocol, format);
        let resolve = ResolveRefRequest { repository: REPOSITORY.into(), ..Default::default() };
        let watch = WatchRefsRequest { repository: REPOSITORY.into(), ..Default::default() };
        let trees = GetTreesRequest {
            repository: REPOSITORY.into(),
            root_tree: hr_proto::pack_oids(&[root]).into(),
            ..Default::default()
        };
        let segments = GetSegmentsRequest {
            repository: REPOSITORY.into(),
            root_tree: hr_proto::pack_oids(&[root]).into(),
            mode: SegmentMode::Checkpoint as i32,
            ..Default::default()
        };
        let lease =
            LeaseRequest { repository: REPOSITORY.into(), node: "n".into(), ..Default::default() };
        let batch = BlobBatch { repository: REPOSITORY.into(), ..Default::default() };
        let refusals: Vec<Status> = running.runtime().block_on(async {
            let mut refusals = Vec::new();
            refusals
                .push(client.resolve_ref(marked(Request::new(resolve), &mark)).await.unwrap_err());
            refusals.push(client.watch_refs(marked(Request::new(watch), &mark)).await.unwrap_err());
            refusals.push(client.get_trees(marked(Request::new(trees), &mark)).await.unwrap_err());
            let batches = Request::new(tokio_stream::iter([batch]));
            refusals.push(client.get_blobs(marked(batches, &mark)).await.unwrap_err());
            refusals.push(
                client.get_segments(marked(Request::new(segments), &mark)).await.unwrap_err(),
            );
            refusals.push(client.lease(marked(Request::new(lease), &mark)).await.unwrap_err());
            refusals
        });
        assert_eq!(refusals.len(), 6);
        for refusal in &refusals {
            assert_eq!(refusal.code(), Code::FailedPrecondition, "{protocol:?} {format:?}");
            assert_eq!(refused_for(refusal), Some(hr_proto::REFUSED_VERSION));
        }
    }
    // Every refused call is in the event log, with its method.
    let refused: Vec<_> = rig
        .events_of(op::SERVER_RPC)
        .into_iter()
        .filter(|event| event.error.as_ref().is_some_and(|error| error.code == "server.version"))
        .collect();
    assert_eq!(refused.len(), 18);
}

fn marked<S>(
    mut request: Request<S>,
    mark: &impl Fn(&mut tonic::metadata::MetadataMap),
) -> Request<S> {
    mark(request.metadata_mut());
    request
}

#[test]
fn a_wrong_repository_is_not_found_and_a_malformed_id_is_invalid() {
    let rig = Rig::new(14, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let main = rig.upstream.rev("main");
    let root = rig.upstream.tree_of(&main);
    let mut client = running.client();
    let other = "another".to_owned();
    let statuses: Vec<Status> = running.runtime().block_on(async {
        let mut statuses = Vec::new();
        let resolve = ResolveRefRequest { repository: other.clone(), ..Default::default() };
        statuses.push(client.resolve_ref(versioned(resolve)).await.unwrap_err());
        let watch = WatchRefsRequest { repository: other.clone(), ..Default::default() };
        statuses.push(client.watch_refs(versioned(watch)).await.unwrap_err());
        let trees = GetTreesRequest {
            repository: other.clone(),
            root_tree: hr_proto::pack_oids(&[root]).into(),
            ..Default::default()
        };
        let mut stream = client.get_trees(versioned(trees)).await.unwrap().into_inner();
        statuses.push(stream.message().await.unwrap_err());
        let batch = BlobBatch { repository: other.clone(), ..Default::default() };
        let mut stream =
            client.get_blobs(versioned(tokio_stream::iter([batch]))).await.unwrap().into_inner();
        statuses.push(stream.message().await.unwrap_err());
        let segments = GetSegmentsRequest {
            repository: other.clone(),
            root_tree: hr_proto::pack_oids(&[root]).into(),
            mode: SegmentMode::Checkpoint as i32,
            ..Default::default()
        };
        let mut stream = client.get_segments(versioned(segments)).await.unwrap().into_inner();
        statuses.push(stream.message().await.unwrap_err());
        let lease =
            LeaseRequest { repository: other.clone(), node: "n".into(), ..Default::default() };
        statuses.push(client.lease(versioned(lease)).await.unwrap_err());
        statuses
    });
    for status in &statuses {
        assert_eq!(status.code(), Code::NotFound, "{status:?}");
    }

    // Nothing is truncated or guessed: a short id is refused.
    let short = running.try_resolve(&[], &[], false).map(|_| ());
    assert!(short.is_ok());
    let invalid: Vec<Status> = running.runtime().block_on(async {
        let mut invalid = Vec::new();
        let resolve = ResolveRefRequest {
            repository: REPOSITORY.into(),
            commits: vec![1u8; 21].into(),
            ..Default::default()
        };
        invalid.push(client.resolve_ref(versioned(resolve)).await.unwrap_err());
        let trees = GetTreesRequest {
            repository: REPOSITORY.into(),
            root_tree: vec![1u8; 19].into(),
            ..Default::default()
        };
        let mut stream = client.get_trees(versioned(trees)).await.unwrap().into_inner();
        invalid.push(stream.message().await.unwrap_err());
        let too_many = GetTreesRequest {
            repository: REPOSITORY.into(),
            root_tree: hr_proto::pack_oids(&[root]).into(),
            have_roots: vec![2u8; 20 * 17].into(),
            ..Default::default()
        };
        let mut stream = client.get_trees(versioned(too_many)).await.unwrap().into_inner();
        invalid.push(stream.message().await.unwrap_err());
        let batch = BlobBatch {
            repository: REPOSITORY.into(),
            lfs_ids: vec![3u8; 31].into(),
            ..Default::default()
        };
        let mut stream =
            client.get_blobs(versioned(tokio_stream::iter([batch]))).await.unwrap().into_inner();
        invalid.push(stream.message().await.unwrap_err());
        let no_mode = GetSegmentsRequest {
            repository: REPOSITORY.into(),
            root_tree: hr_proto::pack_oids(&[root]).into(),
            ..Default::default()
        };
        let mut stream = client.get_segments(versioned(no_mode)).await.unwrap().into_inner();
        invalid.push(stream.message().await.unwrap_err());
        let no_node = LeaseRequest { repository: REPOSITORY.into(), ..Default::default() };
        invalid.push(client.lease(versioned(no_node)).await.unwrap_err());
        invalid
    });
    for status in &invalid {
        assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    }

    // A root the store does not hold, and a commit that is not ingested.
    let absent = Oid::from_bytes([0xcd; 20]);
    assert_eq!(
        running.try_trees(&absent, &[], None).map(|_| ()).unwrap_err().code(),
        Code::NotFound
    );
    let oldest = rig.upstream.first_parents("main")[0];
    let pending = running.try_trees(&root, &[], Some(&oldest)).map(|_| ()).unwrap_err();
    assert_eq!(pending.code(), Code::NotFound);
    // A commit and a root that do not belong together.
    running.resolve(&[], &[oldest], true);
    let mismatch = running.try_trees(&root, &[], Some(&oldest)).map(|_| ()).unwrap_err();
    assert_eq!(mismatch.code(), Code::InvalidArgument);
}

#[test]
fn get_blobs_answers_each_batch_in_order_with_verbatim_frames() {
    let rig = Rig::new(15, 30, 3);
    let up = &rig.upstream;
    // Content that does not compress, larger than two chunks: its frame
    // is cut across messages.
    let mut noise = Vec::with_capacity(700 << 10);
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    while noise.len() < 700 << 10 {
        state =
            state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        noise.extend_from_slice(&state.to_le_bytes());
    }
    let tip = up.commit_file("assets/noise.bin", &noise, "a large file");
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let closure = up.closure(&up.tree_of(&tip));
    let blobs: Vec<Oid> = closure.blobs.iter().copied().collect();
    let absent_blob = Oid::from_bytes([0xee; 20]);
    let absent_lfs = Sha256::from_bytes([0xdd; 32]);

    let (first, second) = blobs.split_at(blobs.len() / 2);
    let mut asked: Vec<ContentId> = first.iter().copied().map(ContentId::Blob).collect();
    asked.insert(1, ContentId::Blob(absent_blob));
    asked.push(ContentId::Lfs(absent_lfs));
    let batch = |batch_id: u64, repository: &str, ids: &[ContentId]| {
        let (blob_oids, lfs_ids) = hr_proto::pack_content_ids(ids);
        BlobBatch {
            repository: repository.into(),
            batch_id,
            blob_oids: blob_oids.into(),
            lfs_ids: lfs_ids.into(),
        }
    };
    let later: Vec<ContentId> = second.iter().copied().map(ContentId::Blob).collect();
    let chunks = running
        .try_blobs(vec![
            batch(7, REPOSITORY, &asked),
            // Later messages leave the repository empty.
            batch(3, "", &later),
            batch(9, "", &[]),
        ])
        .unwrap();

    // Batches are answered whole and in arrival order, each ending in
    // exactly one chunk marked last.
    let order: Vec<u64> = chunks.iter().map(|chunk| chunk.batch_id).collect();
    let mut sorted_by_arrival = order.clone();
    sorted_by_arrival.dedup();
    assert_eq!(sorted_by_arrival, [7, 3, 9]);
    for batch_id in [7u64, 3, 9] {
        let of_batch: Vec<_> = chunks.iter().filter(|chunk| chunk.batch_id == batch_id).collect();
        assert_eq!(of_batch.iter().filter(|chunk| chunk.last).count(), 1);
        assert!(of_batch.last().unwrap().last);
        for chunk in &of_batch {
            assert!(chunk.frames.len() <= hr_proto::CHUNK_BYTES);
            if !chunk.last {
                assert!(chunk.missing_blob_oids.is_empty() && chunk.missing_lfs_ids.is_empty());
            }
        }
    }
    let stream_of = |batch_id: u64| -> Vec<u8> {
        chunks
            .iter()
            .filter(|chunk| chunk.batch_id == batch_id)
            .flat_map(|chunk| chunk.frames.iter().copied())
            .collect()
    };
    // The frames of a batch, concatenated, are its blobs in request
    // order, and each decodes to what stock git has.
    for (batch_id, wanted) in [(7u64, first), (3, second)] {
        let got = decode_frames(&stream_of(batch_id));
        let ids: Vec<ContentId> = got.iter().map(|(id, _)| *id).collect();
        let wanted_ids: Vec<ContentId> = wanted.iter().copied().map(ContentId::Blob).collect();
        assert_eq!(ids, wanted_ids);
        for ((_, content), oid) in got.iter().zip(wanted) {
            assert_eq!(content, &up.blob(oid), "blob {oid}");
        }
    }
    assert!(stream_of(9).is_empty());
    let last = chunks.iter().find(|chunk| chunk.batch_id == 7 && chunk.last).unwrap();
    assert_eq!(
        hr_proto::content_ids(&last.missing_blob_oids, &last.missing_lfs_ids).unwrap(),
        [ContentId::Blob(absent_blob), ContentId::Lfs(absent_lfs)]
    );
    // The large frame was cut: its batch took more than two messages.
    let noise_blob: Oid = up.git(&["rev-parse", "HEAD:assets/noise.bin"]).parse().unwrap();
    let holder = if first.contains(&noise_blob) { 7 } else { 3 };
    assert!(chunks.iter().filter(|chunk| chunk.batch_id == holder).count() > 2);

    let counters = running.server().counters();
    assert_eq!(counters.get(Counter::ServerBlobBatches), 3);
    let event = rig
        .events_of(op::SERVER_RPC)
        .into_iter()
        .find(|event| event.fields["method"] == "GetBlobs")
        .unwrap();
    assert_eq!(event.fields["batches"], 3);
    assert_eq!(event.fields["frames"], blobs.len());
    assert_eq!(event.fields["missing"], 2);
}

#[test]
fn every_call_counts_and_ends_with_one_event() {
    let rig = Rig::new(16, 20, 3);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let up = &rig.upstream;
    let main = up.rev("main");
    let root = up.tree_of(&main);
    let closure = up.closure(&root);

    running.resolve(&["refs/heads/main"], &[], false);
    let trees = running.trees(&root, &[], Some(&main));
    assert_eq!(trees.trees().len(), closure.trees.len());
    let segments = running.segments(&root, &[], SegmentMode::Checkpoint);
    assert_eq!(segments.done.unwrap().frames, closure.blobs.len() as u64);
    let batch = BlobBatch { repository: REPOSITORY.into(), batch_id: 1, ..Default::default() };
    running.try_blobs(vec![batch]).unwrap();
    let grants = running.try_lease("node-a", &[main], 60).unwrap().grants;
    assert_eq!(grants[0].state, LeaseState::Granted as i32);
    let mut watch = running.watch(&[], 0);
    assert_eq!(running.next_event(&mut watch).r#ref, "refs/heads/main");
    drop(watch);

    let counters = running.server().counters();
    let report: Vec<(&str, u64)> = Counter::ALL
        .iter()
        .filter(|counter| counter.name().starts_with("server."))
        .map(|counter| (counter.name(), counters.get(*counter)))
        .collect();
    // The numbers of this run, for the package report.
    println!("server counters of the fixture run: {report:?}");
    assert_eq!(
        report,
        [
            ("server.ingest.commits", 1),
            ("server.ingest.trees", closure.trees.len() as u64),
            ("server.ingest.blobs", closure.blobs.len() as u64),
            ("server.mirror.fetches", 1),
            ("server.ref_events", 1),
            ("server.rpc.resolve", 1),
            ("server.rpc.trees", 1),
            ("server.rpc.blob_batches", 1),
            ("server.rpc.segments", 1),
            ("server.rpc.lease", 1),
        ]
    );
    let ingest = &rig.events_of(op::SERVER_INGEST)[0];
    println!(
        "ingest of the fixture tip: {} ns, steps {:?}, fields {:?}",
        ingest.dur_ns, ingest.steps, ingest.fields
    );
    assert_eq!(ingest.commit.as_deref(), Some(main.to_string().as_str()));
    assert_eq!(ingest.fields["priority"], "watched");
    assert_eq!(ingest.counters["server.ingest.trees"], closure.trees.len() as u64);

    // The watch ends when the server sees the node gone, at its next
    // heartbeat; the other five ended with their answers.
    running.stop();
    let mut methods: Vec<String> = rig
        .events_of(op::SERVER_RPC)
        .iter()
        .map(|event| event.fields["method"].as_str().unwrap().to_owned())
        .collect();
    methods.sort();
    methods.retain(|method| method != "WatchRefs");
    assert_eq!(methods, ["GetBlobs", "GetSegments", "GetTrees", "Lease", "ResolveRef"]);
}

/// Bytes that do not compress.
pub(crate) fn noise(len: usize, mut state: u64) -> Vec<u8> {
    let mut noise = Vec::with_capacity(len + 8);
    while noise.len() < len {
        state =
            state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        noise.extend_from_slice(&state.to_le_bytes());
    }
    noise.truncate(len);
    noise
}

/// A `GetBlobs` stream whose inbound half fails did not answer every
/// batch: it ends with a status, never as a success, and its event says
/// that it failed.
#[test]
fn a_blob_stream_whose_request_breaks_ends_with_a_status() {
    let rig = Rig::new(17, 20, 2);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let up = &rig.upstream;
    let root = up.tree_of(&up.rev("main"));
    let blob = *up.closure(&root).blobs.iter().next().unwrap();
    let batch = |batch_id: u64, repository: &str, blob_oids: Vec<u8>| BlobBatch {
        repository: repository.into(),
        batch_id,
        blob_oids: blob_oids.into(),
        ..Default::default()
    };
    let batches = vec![
        batch(1, REPOSITORY, hr_proto::pack_oids(&[blob])),
        // One message over the protocol's bound: the server's decoder
        // refuses it, and the inbound stream ends with that error.
        batch(2, "", vec![0x11u8; hr_proto::MAX_MESSAGE_BYTES + 20]),
        batch(3, "", hr_proto::pack_oids(&[blob])),
    ];
    let mut client = running.client();
    let (answered, end) = running.runtime().block_on(async {
        let mut stream =
            client.get_blobs(versioned(tokio_stream::iter(batches))).await.unwrap().into_inner();
        let mut answered = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(60), stream.message()).await {
                Err(_) => break (answered, Err(Status::deadline_exceeded("no end in 60 s"))),
                Ok(Ok(Some(chunk))) => answered.push((chunk.batch_id, chunk.last)),
                Ok(Ok(None)) => break (answered, Ok(())),
                Ok(Err(status)) => break (answered, Err(status)),
            }
        }
    });
    assert_eq!(answered, [(1, true)], "the batch before the break was answered");
    let status = end.expect_err("two batches were never answered and the stream ended OK");
    assert_eq!(status.code(), Code::OutOfRange, "{status:?}");
    running.stop();
    let events = rig.events_of(op::SERVER_RPC);
    let event = events.iter().find(|event| event.fields["method"] == "GetBlobs").unwrap();
    assert!(event.error.is_some(), "the call's event says it ended well: {event:?}");
}

/// Streams that nobody reads keep their producers waiting. However many
/// there are, a node can still resolve a ref and renew a lease, and
/// when the readers are gone the streams' places are free again.
#[test]
fn streams_nobody_reads_do_not_keep_other_calls_waiting() {
    let rig = Rig::new(18, 12, 2);
    let up = &rig.upstream;
    // One blob that does not compress, 140 KB: one frame per chunk.
    let main = up.commit_file("big.bin", &noise(140_000, 0x18), "incompressible");
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let blob: Oid = up.git(&["rev-parse", "main:big.bin"]).parse().unwrap();
    let resolve = || -> Result<Duration, String> {
        let mut client = running.client();
        let request = ResolveRefRequest {
            repository: REPOSITORY.into(),
            refs: vec!["refs/heads/main".into()],
            ..Default::default()
        };
        let started = Instant::now();
        running.runtime().block_on(async {
            let call = client.resolve_ref(versioned(request));
            match tokio::time::timeout(Duration::from_secs(20), call).await {
                Ok(Ok(_)) => Ok(started.elapsed()),
                Ok(Err(status)) => Err(format!("{status:?}")),
                Err(_) => Err("no answer in 20 s".into()),
            }
        })
    };
    resolve().unwrap();

    // Each stream asks for the same blob 24 times (3.4 MB of frames,
    // more than its queue and its window hold) and never reads.
    let batch = BlobBatch {
        repository: REPOSITORY.into(),
        batch_id: 1,
        blob_oids: hr_proto::pack_oids(&vec![blob; 24]).into(),
        ..Default::default()
    };
    // More streams than the runtime has blocking threads (512).
    let mut held = Vec::new();
    for _ in 0..10 {
        let client = running.client();
        for _ in 0..60 {
            let (mut client, batch) = (client.clone(), batch.clone());
            let opened = running.runtime().block_on(async {
                let call = client.get_blobs(versioned(tokio_stream::iter(vec![batch])));
                tokio::time::timeout(Duration::from_secs(20), call).await
            });
            held.push(opened.expect("a stream did not open within 20 s").unwrap().into_inner());
        }
    }
    assert_eq!(held.len(), 600);
    // Time for every producer that can start to fill its queue.
    std::thread::sleep(Duration::from_secs(3));

    let during = resolve();
    assert!(during.is_ok(), "ResolveRef while 600 unread streams are open: {during:?}");
    let lease = running.try_lease("node-a", &[main], 60).unwrap();
    assert_eq!(lease.grants[0].state, LeaseState::Granted as i32);
    // A unary call with its own blocking work is answered as well.
    let again = running.resolve(&[], &[main], true);
    assert_eq!(again.items[0].state, IngestState::Ingested as i32);

    // The readers go away: a new stream is produced and read to its end.
    drop(held);
    let one = BlobBatch { blob_oids: hr_proto::pack_oids(&[blob]).into(), ..batch };
    let chunks = running.try_blobs(vec![one]).unwrap();
    assert!(chunks.last().unwrap().last);
    let frames: Vec<u8> = chunks.iter().flat_map(|chunk| chunk.frames.to_vec()).collect();
    assert_eq!(decode_frames(&frames).len(), 1);
}

/// The verification of the server's ledger row, as far as a server
/// alone shows it: a test client with an empty store makes a ref's
/// commit present (every tree record and every blob the commit
/// reaches, each checked against stock git) in three requests, at
/// either tree size. B-COLD-FETCH-REQUESTS allows 32. After them a
/// node holds all a create reads, so a create needs no request
/// (B-CREATE-NET-RPCS); that a create makes none is a node's to show.
#[test]
fn a_test_client_makes_a_commit_present_in_three_requests_at_any_tree_size() {
    for (seed, files) in [(91u64, 24usize), (92, 600)] {
        let rig = Rig::new(seed, files, 2);
        let up = &rig.upstream;
        let running = rig.start(&["refs/heads/main"]);
        running.poll();
        // Request 1: the ref.
        let item = running.resolve(&["refs/heads/main"], &[], true).items.remove(0);
        assert_eq!(item.state, IngestState::Ingested as i32);
        let (commit, root) = (oid_of(&item.commit), oid_of(&item.root_tree));
        assert_eq!((commit, root), (up.rev("main"), up.tree_of(&up.rev("main"))));
        // Request 2: every tree record of the commit.
        let trees = running.trees(&root, &[], Some(&commit));
        // Request 3: every blob, as one checkpoint stream.
        let segments = running.segments(&root, &[], SegmentMode::Checkpoint);
        running.stop();

        let closure = up.closure(&root);
        let held: std::collections::BTreeSet<Oid> = trees.trees().into_iter().collect();
        assert_eq!(held, closure.trees, "every tree of the commit, by stock git");
        let mut blobs = std::collections::BTreeSet::new();
        for (id, content) in decode_frames(&segments.bytes) {
            let ContentId::Blob(oid) = id else { panic!("the fixture has no LFS objects") };
            assert!(content == up.blob(&oid), "blob {oid}");
            blobs.insert(oid);
        }
        assert_eq!(blobs, closure.blobs, "every blob of the commit, by stock git");

        let mut methods: Vec<String> = rig
            .events_of(op::SERVER_RPC)
            .iter()
            .map(|event| event.fields["method"].as_str().unwrap().to_owned())
            .collect();
        methods.sort();
        assert_eq!(methods, ["GetSegments", "GetTrees", "ResolveRef"]);
        println!(
            "B-COLD-FETCH-REQUESTS: {} trees and {} blobs ({files} fixture files) present after \
             {} requests",
            closure.trees.len(),
            closure.blobs.len(),
            methods.len()
        );
    }
}
