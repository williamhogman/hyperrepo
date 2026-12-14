//! The request budgets of the fetcher on a fixture repository made by
//! stock git and ingested as the server ingests: B-MISS-REQUESTS (a
//! cold crawl), B-COLD-FETCH-REQUESTS (a cold prefetch) and
//! B-CREATE-NET-RPCS (`ensure_snapshot`). The counts are read from the
//! fake server's call log and printed as `RESULT` lines.
//!
//! What the node ends up holding is compared with what stock git says
//! the commit holds: the listing of `git ls-tree` and the bytes of
//! `git cat-file`.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::BTreeMap;
use std::io::Write;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use hr_api::config::FetchConfig;
use hr_common::Counter;
use hr_core::{ContentId, Oid};
use hr_fetch::fake::Call;
use hr_fetch::fetcher::BlobWant;
use hr_store::Frame;
use hr_testkit::{FixtureConfig, GitEnv};
use support::{FixtureServer, Node, far, wants_below};

/// The thresholds, restated from `bench/budgets.toml` where they have
/// their home: a test of this crate cannot read the gate's file.
const B_MISS_REQUESTS: usize = 64;
const B_COLD_FETCH_REQUESTS: usize = 32;
const B_CREATE_NET_RPCS_AT_A_NEW_COMMIT: u64 = 2;

fn fixture(files: usize) -> FixtureServer {
    FixtureServer::start(
        &format!("hr-fetch-fixture-{files}"),
        &FixtureConfig { seed: 7, files, commits: 5 },
    )
    .unwrap()
}

/// Every blob of `HEAD` as stock git has it: object id to content.
fn git_blobs(server: &FixtureServer) -> BTreeMap<Oid, Vec<u8>> {
    let env = GitEnv::prepare(&server.dir.path().join("env"), server.dir.path()).unwrap();
    let repo = server.repo();
    let listing = env.git_ok(&repo, 0, &["ls-tree", "-r", "-z", "HEAD"]).unwrap().stdout;
    let mut oids = Vec::new();
    for line in listing.split(|byte| *byte == 0).filter(|line| !line.is_empty()) {
        // `<mode> <type> <oid>\t<path>`
        let text = String::from_utf8_lossy(line);
        let mut fields = text.split(['\t', ' ']);
        let (_mode, kind, oid) =
            (fields.next().unwrap(), fields.next().unwrap(), fields.next().unwrap());
        if kind == "blob" {
            oids.push(oid.parse::<Oid>().unwrap());
        }
    }
    let mut child = env
        .command(env.git_program(), 0)
        .current_dir(&repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let asked = oids.clone();
    let feeder = std::thread::spawn(move || {
        for oid in asked {
            writeln!(stdin, "{oid}").unwrap();
        }
    });
    let output = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    assert!(output.status.success());
    let mut rest = output.stdout.as_slice();
    let mut blobs = BTreeMap::new();
    for oid in oids {
        // `<oid> blob <size>\n<content>\n`
        let end = rest.iter().position(|byte| *byte == b'\n').unwrap();
        let header = String::from_utf8_lossy(&rest[..end]).into_owned();
        let size: usize = header.rsplit(' ').next().unwrap().parse().unwrap();
        assert!(header.starts_with(&oid.to_string()), "{header}");
        blobs.insert(oid, rest[end + 1..end + 1 + size].to_vec());
        rest = &rest[end + 2 + size..];
    }
    blobs
}

/// Asserts that the node holds exactly the files of `HEAD` that stock
/// git lists, with the bytes stock git prints.
fn assert_node_equals_git(node: &Node, server: &FixtureServer) {
    let git = git_blobs(server);
    let wants = wants_below(&node.trees, server.head, server.head_tree);
    let listed: std::collections::BTreeSet<Oid> = wants
        .iter()
        .map(|want| match want.id {
            ContentId::Blob(oid) => oid,
            ContentId::Lfs(_) => panic!("the fixture has no LFS content"),
        })
        .collect();
    assert_eq!(listed, git.keys().copied().collect());
    for (oid, content) in &git {
        assert_eq!(&node.content(&ContentId::Blob(*oid)), content, "blob {oid}");
    }
}

/// Waits until the node holds every wanted blob: a read is answered
/// when its frame verified, and the store commit follows.
fn wait_until_stored(node: &Node, wants: &[BlobWant]) {
    let deadline = far();
    while !wants.iter().all(|want| node.blobs.contains(&want.id)) {
        assert!(Instant::now() < deadline, "the crawl was not stored");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// A cold crawl, as `rg` makes it: `readers` threads take the files in
/// path order; a file whose blob is absent is a parked READ.
fn crawl(node: &Arc<Node>, wants: &Arc<Vec<BlobWant>>, readers: usize) {
    let next = Arc::new(AtomicUsize::new(0));
    let threads: Vec<_> = (0..readers)
        .map(|_| {
            let (node, wants, next) = (node.clone(), wants.clone(), next.clone());
            std::thread::spawn(move || {
                loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some(want) = wants.get(at) else { return };
                    if node.blobs.contains(&want.id) {
                        continue;
                    }
                    match node.read(want, at as u64).unwrap() {
                        hr_fetch::BlobOutcome::Stored => {}
                        hr_fetch::BlobOutcome::Unstored(frame) => {
                            assert_eq!(Frame::parse(&frame).unwrap().id(), want.id);
                        }
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
fn a_cold_crawl_stays_within_the_miss_budget_at_every_size_and_reader_count() {
    let mut counts = Vec::new();
    for files in [60, 1500] {
        let server = fixture(files);
        for (readers, neighbour_max_blobs) in [(1, 256), (12, 256), (1, 4), (12, 4), (1, 1)] {
            let config = FetchConfig { neighbour_max_blobs, ..FetchConfig::default() };
            let node = Arc::new(Node::new("hr-fetch-crawl-node", server.upstream(), config));
            node.fetcher.ensure_snapshot(&server.head, Some(&server.head_tree), far()).unwrap();
            let wants = Arc::new(wants_below(&node.trees, server.head, server.head_tree));
            let before = server.upstream.calls().len();
            crawl(&node, &wants, readers);
            let calls = server.upstream.calls().split_off(before);
            let batches = calls.iter().filter(|call| matches!(call, Call::GetBlobs(_))).count();
            let streams = calls.iter().filter(|call| matches!(call, Call::GetSegments(..))).count();
            println!(
                "RESULT fetch.cold_crawl.requests {} requests files={} readers={readers} \
                 neighbour_max_blobs={neighbour_max_blobs} batches={batches} streams={streams}",
                calls.len(),
                wants.len(),
            );
            // The budget, and its basis: at most 32 miss batches, then
            // segment streams.
            assert!(calls.len() <= B_MISS_REQUESTS, "{} requests", calls.len());
            assert_eq!(calls.len(), batches + streams);
            assert!(batches <= 32, "{batches} batches");
            assert!(streams <= 1, "{streams} streams");
            wait_until_stored(&node, &wants);
            // The node counted the same requests the server saw: the
            // closure delta and what the crawl cost.
            assert_eq!(
                node.counters.get(Counter::FetchRequests),
                1 + calls.len() as u64,
                "fetch.requests"
            );
            assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 0);
            if (readers, neighbour_max_blobs) == (12, 4) {
                assert_node_equals_git(&node, &server);
            }
            counts.push((files, readers, neighbour_max_blobs, calls.len()));
        }
    }
    // The same reader over a tree 25 times the size makes no more
    // requests once the switch is reached: the count has one bound.
    let of = |files, readers, cap| {
        counts.iter().find(|(f, r, c, _)| (*f, *r, *c) == (files, readers, cap)).unwrap().3
    };
    assert_eq!(of(1500, 1, 1), 33);
    assert_eq!(of(60, 1, 1), 33);
    assert_eq!(of(1500, 1, 4), 33);
}

#[test]
fn a_cold_prefetch_takes_the_same_few_requests_at_every_size() {
    for files in [60, 1500] {
        let server = fixture(files);
        // An empty node learns of the pinned ref from a ref event, which
        // carries the commit and its root tree.
        let node = Node::new("hr-fetch-prefetch-node", server.upstream(), FetchConfig::default());
        let ready =
            node.fetcher.ensure_snapshot(&server.head, Some(&server.head_tree), far()).unwrap();
        let report = node.fetcher.prefetch_blobs(&server.head, far()).unwrap();
        let requests = server.upstream.request_count();
        println!(
            "RESULT fetch.cold_prefetch.requests {requests} requests files={files} trees={} \
             blobs={} wire_bytes={}",
            ready.trees_fetched, report.blobs_fetched, report.wire_bytes
        );
        assert_eq!((ready.net_requests, report.net_requests, requests), (1, 1, 2));
        assert!(requests <= B_COLD_FETCH_REQUESTS);
        assert_node_equals_git(&node, &server);
        // Present: nothing more to ask, and every read is a hit.
        assert_eq!(node.fetcher.prefetch_blobs(&server.head, far()).unwrap().net_requests, 0);
        let wants = Arc::new(wants_below(&node.trees, server.head, server.head_tree));
        crawl(&Arc::new(node), &wants, 4);
        assert_eq!(server.upstream.request_count(), 2);

        // A node that is told only the commit resolves it first.
        let node = Node::new("hr-fetch-prefetch-named", server.upstream(), FetchConfig::default());
        let report = node.fetcher.prefetch_blobs(&server.head, far()).unwrap();
        assert_eq!(report.net_requests, 3);
    }
}

#[test]
fn following_a_ref_costs_two_requests_a_commit_and_creation_costs_none() {
    let server = fixture(300);
    let node = Node::new("hr-fetch-follow-node", server.upstream(), FetchConfig::default());
    let mut blobs = 0;
    for (number, (commit, root_tree)) in server.history.iter().enumerate() {
        let before = server.upstream.request_count();
        // B-CREATE-NET-RPCS: at most two requests where the trees are
        // not on the node, here one because the root is known.
        let ready = node.fetcher.ensure_snapshot(commit, Some(root_tree), far()).unwrap();
        assert!(ready.net_requests <= B_CREATE_NET_RPCS_AT_A_NEW_COMMIT);
        let report = node.fetcher.prefetch_blobs(commit, far()).unwrap();
        let requests = server.upstream.request_count() - before;
        println!(
            "RESULT fetch.follow.requests {requests} requests commit={number} trees={} blobs={} \
             wire_bytes={}",
            ready.trees_fetched, report.blobs_fetched, report.wire_bytes
        );
        assert!(requests <= 2, "commit {number}: {requests} requests");
        blobs += report.blobs_fetched;
        // And none where they are: a create at this commit asks nothing.
        for root in [None, Some(root_tree)] {
            assert_eq!(node.fetcher.ensure_snapshot(commit, root, far()).unwrap().net_requests, 0);
        }
        assert_eq!(server.upstream.request_count() - before, requests);
    }
    // Each commit brought only what it added: together, and with the
    // ignore and attribute blobs that came with the trees, they are the
    // blobs of the whole history, each stored once.
    assert_eq!(node.counters.get(Counter::FetchBlobs), node.blobs.stats().frames);
    assert!(blobs <= node.blobs.stats().frames);
    assert!(blobs > 0);
    assert_node_equals_git(&node, &server);
    // Without a root the node resolves: two requests, the bound.
    let fresh = Node::new("hr-fetch-follow-fresh", server.upstream(), FetchConfig::default());
    let ready = fresh.fetcher.ensure_snapshot(&server.head, None, far()).unwrap();
    assert_eq!(ready.net_requests, B_CREATE_NET_RPCS_AT_A_NEW_COMMIT);
}
