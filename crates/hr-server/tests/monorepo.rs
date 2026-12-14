//! The server over a real repository: ingest and serve numbers.
//!
//! Not a pass or fail test of speed: it prints counters and times for
//! the package report and asserts only what must hold on any machine
//! (what is served is complete). It needs a copy of the monorepo, so a
//! plain `cargo test` reports it as ignored, never as passed. Run with
//! `--ignored`, it needs two variables and fails without them:
//!
//! - `HR_SERVER_MONOREPO`: the upstream, a bare repository;
//! - `HR_SERVER_MONOREPO_STATE`: the server's state directory. A mirror
//!   that exists there is used as it is.
//!
//! `HR_SERVER_MONOREPO_RANGE` is how many first-parent commits before
//! the tip are ingested on demand (default 1,000). The script
//! `scripts/vm-monorepo.sh` runs it on the Linux test VM. Times taken
//! on a shared machine are indications (R-PERF-QUIET-MACHINE-FOR-TIME).

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hr_api::event::{Event, MemorySink, op};
use hr_common::Counter;
use hr_core::{ContentId, Oid};
use hr_proto::v1::hyperrepo_client::HyperrepoClient;
use hr_proto::v1::{
    BlobBatch, GetSegmentsRequest, GetTreesRequest, IngestState, ResolveRefRequest, SegmentMode,
    segment_chunk, tree_chunk,
};
use hr_server::server::{Server, ServerOptions};
use tokio::runtime::Runtime;
use tonic::Request;
use tonic::codegen::tokio_stream;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;

const REPOSITORY: &str = "monorepo";
const WATCHED: &str = "refs/heads/main";

fn versioned<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    let metadata = request.metadata_mut();
    metadata
        .insert(hr_proto::META_PROTOCOL_VERSION, MetadataValue::from(hr_proto::PROTOCOL_VERSION));
    metadata
        .insert(hr_proto::META_ACCEPT_STORE_FORMAT, MetadataValue::from(hr_store::FORMAT_VERSION));
    request
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1 << 20)
}

/// The value at a percentile of a sorted list.
fn percentile(sorted: &[u64], percent: usize) -> u64 {
    sorted[(sorted.len() - 1) * percent / 100]
}

fn load() -> String {
    std::fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "unknown".into(),
        |text| text.split(' ').take(3).collect::<Vec<_>>().join(" "),
    )
}

struct Stack {
    server: Arc<Server>,
    events: Arc<MemorySink>,
    runtime: Runtime,
    endpoint: String,
}

impl Stack {
    fn client(&self) -> HyperrepoClient<Channel> {
        let endpoint = tonic::transport::Endpoint::from_shared(self.endpoint.clone())
            .unwrap()
            .tcp_nodelay(true)
            .initial_stream_window_size(hr_proto::H2_STREAM_WINDOW)
            .initial_connection_window_size(hr_proto::H2_CONNECTION_WINDOW);
        let channel = self.runtime.block_on(endpoint.connect()).unwrap();
        HyperrepoClient::new(channel).max_decoding_message_size(hr_proto::MAX_MESSAGE_BYTES)
    }

    fn ingests(&self) -> Vec<Event> {
        let mut events = self.events.events();
        events.retain(|event| event.op == op::SERVER_INGEST && event.commit.is_some());
        events
    }

    /// Wait until the ingest worker has maintained the store.
    fn settle(&self) -> Option<Event> {
        loop {
            let mut events = self.events.events();
            events.retain(|event| event.op == op::SERVER_INGEST);
            match events.pop() {
                Some(last) if last.fields.contains_key("maintenance") => return Some(last),
                None => return None,
                Some(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    /// One `GetTrees` call: records, wire bytes of records and aux
    /// frames, aux blobs, and the records themselves when asked for.
    fn trees(&self, root: &Oid, haves: &[Oid], commit: &Oid, keep: bool) -> TreesRun {
        let request = GetTreesRequest {
            repository: REPOSITORY.into(),
            root_tree: hr_proto::pack_oids(&[*root]).into(),
            have_roots: hr_proto::pack_oids(haves).into(),
            commit: hr_proto::pack_oids(&[*commit]).into(),
        };
        let mut client = self.client();
        let started = Instant::now();
        let mut run = TreesRun::default();
        self.runtime.block_on(async {
            let mut stream = client.get_trees(versioned(request)).await.unwrap().into_inner();
            while let Some(chunk) = stream.message().await.unwrap() {
                match chunk.part.unwrap() {
                    tree_chunk::Part::Trees(trees) => {
                        for record in trees.records {
                            run.wire_bytes += record.len() as u64;
                            if keep {
                                run.records.push(record.to_vec());
                            }
                        }
                    }
                    tree_chunk::Part::AuxFrames(frames) => run.wire_bytes += frames.len() as u64,
                    tree_chunk::Part::Done(done) => run.done = Some((done.records, done.aux_blobs)),
                }
            }
        });
        run.took = started.elapsed();
        run
    }

    /// Fetch `ids` in batches of `batch` over `streams` connections,
    /// one `GetBlobs` stream each. Returns frames, wire bytes and time.
    fn blobs(&self, ids: &[ContentId], batch: usize, streams: usize) -> (u64, u64, Duration) {
        let batches: Vec<BlobBatch> = ids
            .chunks(batch)
            .enumerate()
            .map(|(index, ids)| {
                let (blob_oids, lfs_ids) = hr_proto::pack_content_ids(ids);
                BlobBatch {
                    repository: REPOSITORY.into(),
                    batch_id: index as u64,
                    blob_oids: blob_oids.into(),
                    lfs_ids: lfs_ids.into(),
                }
            })
            .collect();
        let per_stream = batches.len().div_ceil(streams);
        let shares: Vec<(HyperrepoClient<Channel>, Vec<BlobBatch>)> =
            batches.chunks(per_stream).map(|share| (self.client(), share.to_vec())).collect();
        let started = Instant::now();
        let (frames, bytes) = self.runtime.block_on(async {
            let mut tasks = Vec::new();
            for (mut client, share) in shares {
                tasks.push(tokio::spawn(async move {
                    let mut stream = client
                        .get_blobs(versioned(tokio_stream::iter(share)))
                        .await
                        .unwrap()
                        .into_inner();
                    let (mut bytes, mut missing) = (0u64, 0usize);
                    while let Some(chunk) = stream.message().await.unwrap() {
                        bytes += chunk.frames.len() as u64;
                        missing += chunk.missing_blob_oids.len() + chunk.missing_lfs_ids.len();
                    }
                    assert_eq!(missing, 0, "the server lacks blobs of a commit it ingested");
                    bytes
                }));
            }
            let mut bytes = 0u64;
            for task in tasks {
                bytes += task.await.unwrap();
            }
            (ids.len() as u64, bytes)
        });
        (frames, bytes, started.elapsed())
    }

    /// One `GetSegments` call from offset zero: frames, bytes, time.
    fn segments(&self, root: &Oid, haves: &[Oid], mode: SegmentMode) -> (u64, u64, Duration) {
        let request = GetSegmentsRequest {
            repository: REPOSITORY.into(),
            root_tree: hr_proto::pack_oids(&[*root]).into(),
            have_roots: hr_proto::pack_oids(haves).into(),
            mode: mode as i32,
            offset: 0,
            stream_id: Vec::new().into(),
        };
        let mut client = self.client();
        let started = Instant::now();
        let (frames, bytes) = self.runtime.block_on(async {
            let mut stream = client.get_segments(versioned(request)).await.unwrap().into_inner();
            let mut received = 0u64;
            let mut done = None;
            while let Some(chunk) = stream.message().await.unwrap() {
                match chunk.part.unwrap() {
                    segment_chunk::Part::Begin(_) => {}
                    segment_chunk::Part::Frames(frames) => received += frames.len() as u64,
                    segment_chunk::Part::Done(end) => done = Some(end),
                }
            }
            let done = done.expect("the stream ended without SegmentsDone");
            assert_eq!(done.bytes, received);
            (done.frames, done.bytes)
        });
        (frames, bytes, started.elapsed())
    }
}

#[derive(Default)]
struct TreesRun {
    records: Vec<Vec<u8>>,
    wire_bytes: u64,
    done: Option<(u64, u64)>,
    took: Duration,
}

#[test]
#[ignore = "needs a copy of the monorepo: scripts/vm-monorepo.sh sets it up and runs this"]
fn ingest_and_serve_the_monorepo() {
    let (Some(upstream), Some(state)) = (
        std::env::var_os("HR_SERVER_MONOREPO").map(PathBuf::from),
        std::env::var_os("HR_SERVER_MONOREPO_STATE").map(PathBuf::from),
    ) else {
        panic!("HR_SERVER_MONOREPO and HR_SERVER_MONOREPO_STATE are not set");
    };
    let range: usize = std::env::var("HR_SERVER_MONOREPO_RANGE")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(1_000);
    println!("load at start: {}", load());

    let events = Arc::new(MemorySink::default());
    let options = ServerOptions {
        repository: REPOSITORY.into(),
        state_dir: state.clone(),
        upstream: upstream.to_string_lossy().into_owned(),
        watched_refs: vec![WATCHED.into()],
        resolve_lfs: false,
        git: "git".into(),
        heartbeat: Duration::from_secs(15),
        limits: hr_server::server::Limits::default(),
    };
    let server = Arc::new(Server::open(options, events.clone()).unwrap());
    let counters = Arc::clone(server.counters());

    // The mirror, by stock git fetch.
    let started = Instant::now();
    server.upkeep().fetch().unwrap();
    println!("mirror fetch: {:.0} ms", ms(started.elapsed()));

    // The tip of the watched ref: a full ingest into an empty store.
    let started = Instant::now();
    let published = server.upkeep().sync().unwrap();
    let sync = started.elapsed();
    let tip_state = server.upkeep().resolve(WATCHED).map(|commit| server.ingest().state(&commit));
    assert_eq!(published, 1, "{WATCHED} was not published: {tip_state:?}");
    let tip_event = events
        .events()
        .into_iter()
        .find(|event| event.op == op::SERVER_INGEST && event.commit.is_some())
        .unwrap();
    let tip: Oid = tip_event.commit.as_deref().unwrap().parse().unwrap();
    let root: Oid = tip_event.fields["root_tree"].as_str().unwrap().parse().unwrap();
    let step = |event: &Event, name: &str| {
        event.steps.iter().find(|step| step.name == name).map_or(0, |step| step.dur_ns)
    };
    let (trees, blobs) =
        (counters.get(Counter::ServerIngestTrees), counters.get(Counter::ServerIngestBlobs));
    let ingest_secs = step(&tip_event, "ingest") as f64 / 1e9;
    println!(
        "tip {tip}: fetch-to-published {:.0} ms; ingest {:.0} ms, attribute check {:.0} ms over {} \
         paths; {trees} trees and {blobs} blobs ({:.1} MiB of content) inserted: {:.0} trees/s, \
         {:.0} blobs/s, {:.1} MiB/s",
        ms(sync),
        ingest_secs * 1e3,
        step(&tip_event, "attributes") as f64 / 1e6,
        tip_event.fields["attribute_paths"],
        mib(tip_event.fields["blob_bytes"].as_u64().unwrap()),
        trees as f64 / ingest_secs,
        blobs as f64 / ingest_secs,
        mib(tip_event.fields["blob_bytes"].as_u64().unwrap()) / ingest_secs,
    );

    // Serve on loopback.
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let listener = runtime.block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0))).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = {
        let server = Arc::clone(&server);
        runtime.spawn(async move {
            server
                .serve(listener, async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        })
    };
    let stack = Stack { server, events, runtime, endpoint };

    // A range of first-parent commits, asked for by id as a node would,
    // nearest first, 50 per call.
    let listing = Command::new("git")
        .arg("--git-dir")
        .arg(state.join("mirror.git"))
        .args(["rev-list", "--first-parent", "-n", &(range + 1).to_string(), &tip.to_string()])
        .output()
        .unwrap();
    assert!(listing.status.success());
    let chain: Vec<Oid> = String::from_utf8(listing.stdout)
        .unwrap()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect();
    assert_eq!(chain[0], tip);
    let before =
        (counters.get(Counter::ServerIngestTrees), counters.get(Counter::ServerIngestBlobs));
    let started = Instant::now();
    let mut roots: Vec<Oid> = vec![root];
    let mut client = stack.client();
    for commits in chain[1..].chunks(50) {
        let request = ResolveRefRequest {
            repository: REPOSITORY.into(),
            refs: Vec::new(),
            commits: hr_proto::pack_oids(commits).into(),
            ingest: true,
        };
        let answer = stack.runtime.block_on(client.resolve_ref(versioned(request))).unwrap();
        for item in answer.into_inner().items {
            assert_eq!(item.state, IngestState::Ingested as i32, "{}", item.refusal);
            roots.push(Oid::from_slice(&item.root_tree).unwrap());
        }
    }
    let range_took = started.elapsed();
    let ranged = &stack.ingests()[1..];
    assert_eq!(ranged.len(), chain.len() - 1);
    let sorted = |pick: &dyn Fn(&Event) -> u64| {
        let mut values: Vec<u64> = ranged.iter().map(pick).collect();
        values.sort_unstable();
        values
    };
    let spread = |name: &str, values: &[u64]| {
        println!(
            "  {name}: p50 {:.2} ms, p90 {:.2} ms, p99 {:.2} ms, max {:.2} ms",
            percentile(values, 50) as f64 / 1e6,
            percentile(values, 90) as f64 / 1e6,
            percentile(values, 99) as f64 / 1e6,
            percentile(values, 100) as f64 / 1e6,
        );
    };
    let (range_trees, range_blobs) = (
        counters.get(Counter::ServerIngestTrees) - before.0,
        counters.get(Counter::ServerIngestBlobs) - before.1,
    );
    let ingest_total: u64 = ranged.iter().map(|event| step(event, "ingest")).sum();
    println!(
        "range of {} first-parent commits before the tip, on demand: {:.1} s wall, {:.1} commits/s; \
         {range_trees} trees and {range_blobs} blobs inserted ({:.1} trees and {:.1} blobs per \
         commit); inside hr-ingest {:.0} trees/s and {:.0} blobs/s",
        ranged.len(),
        range_took.as_secs_f64(),
        ranged.len() as f64 / range_took.as_secs_f64(),
        range_trees as f64 / ranged.len() as f64,
        range_blobs as f64 / ranged.len() as f64,
        range_trees as f64 / (ingest_total as f64 / 1e9),
        range_blobs as f64 / (ingest_total as f64 / 1e9),
    );
    spread("per commit, whole", &sorted(&|event| event.dur_ns));
    spread("per commit, hr-ingest", &sorted(&|event| step(event, "ingest")));
    spread("per commit, attribute check", &sorted(&|event| step(event, "attributes")));
    let asked = sorted(&|event| event.fields["attribute_paths"].as_u64().unwrap());
    println!(
        "  attribute paths asked per commit: p50 {}, p90 {}, max {}; commits that needed no git \
         process for attributes: {}",
        percentile(&asked, 50),
        percentile(&asked, 90),
        percentile(&asked, 100),
        asked.iter().filter(|paths| **paths == 0).count(),
    );
    if let Some(maintained) = stack.settle() {
        println!("store maintenance after the range: {:.0} ms", maintained.dur_ns as f64 / 1e6);
    }

    // Closure deltas: the tip for a node that holds a commit 1, 100 and
    // 1,000 back, and for a node that holds nothing.
    let whole = stack.trees(&root, &[], &tip, true);
    let (records, aux) = whole.done.unwrap();
    println!(
        "GetTrees, whole closure: {records} records, {aux} aux blobs, {:.2} MiB on the wire, {:.1} ms",
        mib(whole.wire_bytes),
        ms(whole.took)
    );
    for distance in [1usize, 100, 1_000] {
        let Some(have) = roots.get(distance) else { continue };
        let mut runs: Vec<TreesRun> =
            (0..7).map(|_| stack.trees(&root, &[*have], &tip, false)).collect();
        runs.sort_by_key(|run| run.took);
        let (records, aux) = runs[0].done.unwrap();
        println!(
            "GetTrees, tip for a node {distance} first-parent commits behind: {records} records, \
             {aux} aux blobs, {} bytes on the wire; {:.2} ms best, {:.2} ms median of 7 (client \
             wall time, connection setup included)",
            runs[0].wire_bytes,
            ms(runs[0].took),
            ms(runs[3].took),
        );
    }
    let mut server_side: Vec<u64> = stack
        .events
        .events()
        .iter()
        .filter(|event| event.op == op::SERVER_RPC && event.fields["method"] == "GetTrees")
        .filter(|event| event.fields["have_roots"] == 1)
        .map(|event| event.dur_ns)
        .collect();
    server_side.sort_unstable();
    spread("GetTrees deltas, server side (walk and send)", &server_side);

    // Every blob of the tip, by id.
    let mut ids: Vec<ContentId> = Vec::new();
    let mut seen = HashSet::new();
    for record in &whole.records {
        let view = hr_store::TreeView::parse(record).unwrap();
        for entry in view.iter() {
            if let Some(id) = entry.unwrap().content_id()
                && seen.insert(id)
            {
                ids.push(id);
            }
        }
    }
    println!("the tip has {} distinct blobs", ids.len());
    for (batch, streams) in [(32usize, 1usize), (256, 1), (256, 4)] {
        let (frames, bytes, took) = stack.blobs(&ids, batch, streams);
        println!(
            "GetBlobs, batches of {batch} on {streams} stream(s): {frames} frames, {:.1} MiB in \
             {:.0} ms: {:.0} blobs/s, {:.0} MiB/s, {} requests",
            mib(bytes),
            ms(took),
            frames as f64 / took.as_secs_f64(),
            mib(bytes) / took.as_secs_f64(),
            ids.len().div_ceil(batch),
        );
    }

    // Bulk: a checkpoint of the tip, and the delta for a node far behind.
    for (name, mode, haves) in [
        ("checkpoint of the tip", SegmentMode::Checkpoint, Vec::new()),
        (
            "delta for a node at the far end of the range",
            SegmentMode::Delta,
            vec![*roots.last().unwrap()],
        ),
    ] {
        let (frames, bytes, took) = stack.segments(&root, &haves, mode);
        println!(
            "GetSegments, {name}: {frames} frames, {:.1} MiB in {:.0} ms: {:.0} frames/s, {:.0} MiB/s",
            mib(bytes),
            ms(took),
            frames as f64 / took.as_secs_f64(),
            mib(bytes) / took.as_secs_f64(),
        );
        if mode == SegmentMode::Checkpoint {
            assert_eq!(frames, ids.len() as u64);
        }
    }

    let store = stack.server.ingest().store();
    let (tree_stats, blob_stats) = (store.trees().stats(), store.blobs().stats());
    println!(
        "store: {} tree records in {} runs, {:.1} MiB; {} blob frames in {} segments, {:.1} MiB \
         stored for {:.1} MiB of content",
        tree_stats.records,
        tree_stats.runs,
        mib(tree_stats.bytes),
        blob_stats.frames,
        blob_stats.segments,
        mib(blob_stats.stored_bytes),
        mib(blob_stats.real_bytes),
    );
    let report: Vec<(&str, u64)> = Counter::ALL
        .iter()
        .filter(|counter| counter.name().starts_with("server."))
        .map(|counter| (counter.name(), counters.get(*counter)))
        .collect();
    println!("server counters: {report:?}");
    println!("load at end: {}", load());

    drop(stop);
    drop(serving);
    let Stack { server, runtime, .. } = stack;
    runtime.shutdown_timeout(Duration::from_secs(30));
    drop(server);
}
