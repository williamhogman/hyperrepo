//! The daemon's parts over a fake kernel and a fake server: the control
//! requests, the adapters over the real fetcher, the control socket and
//! a drain. What needs the holder and a real mount is in `tests/session.rs`.
//!
//! The server is `hr_fetch::FakeUpstream` over stores that hold one or
//! two commits; the node's stores start empty, so every tree and blob a
//! test reads came through the fetcher.

// Helpers outside a test function unwrap too: a failed step of a test is
// a failed test.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::BTreeSet;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use hr_api::config::{FetchConfig, SnapfsConfig};
use hr_api::control::call;
use hr_api::event::{MemorySink, Outcome, op};
use hr_api::snapfs::{EnsureSnapshot, SnapfsReply, SnapfsRequest};
use hr_common::error::{Classify, ErrorKind};
use hr_common::{Counter, Counters, View};
use hr_core::{ContentId, Oid};
use hr_fetch::fake::Call;
use hr_fetch::{FakeUpstream, FetchStores, Fetcher, Roots};
use hr_fuse::abi::{self, Errno, Opcode};
use hr_fuse::fake::{FakeKernel, FakeReply};
use hr_fuse::holder::RequestAge;
use hr_fuse::{FuseError, HeapMem, ThreadBuffers, Transport};
use hr_snapfs::adapters::{FetchMisses, RootsCatalog};
use hr_snapfs::control::{ControlServer, ControlState, HolderLink, handle};
use hr_snapfs::core::Handled;
use hr_snapfs::daemon::{apply_forgets, drain};
use hr_snapfs::node::NodeTable;
use hr_snapfs::{Snapfs, SnapfsDeps};
use hr_store::{BlobStore, TreeStore};

use support::{
    Commit, Entry, Item, SNAPSHOTS, SharedMem, TABLE_WORDS, VIEW, negotiated, pattern, read_in,
    request_bytes, store_commit,
};

/// How long a test waits for something another thread does. Nothing
/// here is timed: a wait that reaches this is a failure.
const DEADLINE: Duration = Duration::from_secs(60);

/// What the holder was told, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Told {
    Ages(Vec<RequestAge>),
    Release,
}

/// A holder that records what a snapfs tells it.
#[derive(Default)]
struct FakeHolder {
    told: Mutex<Vec<Told>>,
    down: Mutex<bool>,
}

impl HolderLink for FakeHolder {
    fn counters(&self) -> Option<Vec<(String, u64)>> {
        if *self.down.lock().unwrap() {
            return None;
        }
        Some(vec![("holder.handovers".to_owned(), 3), ("holder.resends".to_owned(), 2)])
    }

    fn release(&self, ages: &[RequestAge]) -> Result<(), FuseError> {
        let mut told = self.told.lock().unwrap();
        told.push(Told::Ages(ages.to_vec()));
        told.push(Told::Release);
        Ok(())
    }
}

/// A commit of `dirs` directories with `files` files each, a symlink and
/// an executable: every blob has its own content.
fn tree(seed: u32, dirs: u32, files: u32) -> Vec<Item> {
    let mut items: Vec<Item> = (0..dirs)
        .map(|dir| {
            let files = (0..files)
                .map(|file| {
                    let content = pattern(seed * 10_000 + dir * 100 + file, 2_000 + file as usize);
                    Item::File(format!("f{file:02}.txt"), content)
                })
                .collect();
            Item::Dir(format!("d{dir:02}"), files)
        })
        .collect();
    items.push(Item::Link("link".into(), "d00/f00.txt".into()));
    items.push(Item::Exec("run.sh".into(), b"#!/bin/sh\nexit 0\n".to_vec()));
    items
}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A node with empty stores, a fake kernel and a fake server that holds
/// two commits.
struct Node {
    dir: PathBuf,
    upstream: Arc<FakeUpstream>,
    one: Commit,
    two: Commit,
    fetcher: Arc<Fetcher>,
    fs: Arc<Snapfs>,
    kernel: Arc<FakeKernel>,
    transport: Arc<dyn Transport>,
    buffers: ThreadBuffers,
    state: Arc<ControlState>,
    holder: Arc<FakeHolder>,
    counters: Arc<Counters>,
    events: Arc<MemorySink>,
    mem: Arc<HeapMem>,
}

impl Node {
    fn new(name: &str, dirs: u32, files: u32, fetch: FetchConfig) -> Node {
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("hr-snapfs-control-{name}-{}-{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let server_trees = Arc::new(TreeStore::open(&dir.join("server/trees")).unwrap());
        let server_blobs = Arc::new(BlobStore::open(&dir.join("server/blobs")).unwrap());
        let one = store_commit(
            &server_trees,
            &server_blobs,
            Oid::from_bytes([0xa1; 20]),
            &tree(1, dirs, files),
        );
        let two =
            store_commit(&server_trees, &server_blobs, Oid::from_bytes([0xa2; 20]), &tree(2, 2, 2));
        let upstream = Arc::new(FakeUpstream::new(server_trees, server_blobs));
        upstream.set_commit(one.id, one.root);
        upstream.set_commit(two.id, two.root);

        std::fs::create_dir_all(dir.join("node")).unwrap();
        let stores = FetchStores {
            trees: Arc::new(TreeStore::open(&dir.join("node/trees")).unwrap()),
            blobs: Arc::new(BlobStore::open(&dir.join("node/blobs")).unwrap()),
            roots: Arc::new(Roots::open(&dir.join("node/roots")).unwrap()),
        };
        let counters = Arc::new(Counters::new());
        let events = Arc::new(MemorySink::default());
        let fetcher = Arc::new(Fetcher::new(
            Arc::clone(&upstream) as Arc<dyn hr_fetch::Upstream>,
            stores.clone(),
            fetch,
            Arc::clone(&counters),
            Arc::clone(&events) as Arc<dyn hr_api::event::EventSink>,
        ));
        let mem = Arc::new(HeapMem::new(TABLE_WORDS));
        let deps = SnapfsDeps {
            trees: Arc::clone(&stores.trees),
            blobs: Arc::clone(&stores.blobs),
            nodes: NodeTable::open(Box::new(SharedMem(Arc::clone(&mem))), 7, SNAPSHOTS).unwrap(),
            catalog: Arc::new(RootsCatalog::new(Arc::clone(&stores.roots))),
            misses: Arc::new(FetchMisses::new(Arc::clone(&fetcher))),
            counters: Arc::clone(&counters),
            events: Arc::clone(&events) as Arc<dyn hr_api::event::EventSink>,
        };
        let fs = Snapfs::new(deps, negotiated(), SnapfsConfig::default()).unwrap();
        let kernel = FakeKernel::new(2);
        let holder = Arc::new(FakeHolder::default());
        let state = Arc::new(ControlState::new(
            Arc::clone(&fs),
            Arc::clone(&fetcher),
            7,
            Arc::clone(&holder) as Arc<dyn HolderLink>,
        ));
        Node {
            dir,
            upstream,
            one,
            two,
            fetcher,
            fs,
            transport: kernel.transport(0),
            kernel,
            buffers: ThreadBuffers::new(),
            state,
            holder,
            counters,
            events,
            mem,
        }
    }

    fn ensure(&self, commit: &Commit, root_tree: Option<Oid>) -> SnapfsReply {
        let request =
            EnsureSnapshot { view: VIEW, commit: commit.id, root_tree, timeout_ms: 30_000 };
        handle(&self.state, &SnapfsRequest::EnsureSnapshot(request)).unwrap()
    }

    /// Send one request through the fake kernel: what the core did with
    /// it, and its `unique`.
    fn send(&mut self, opcode: Opcode, nodeid: u64, body: &[u8]) -> (Handled, u64) {
        let unique = self.kernel.request(opcode, nodeid, body);
        let mut request = vec![0u8; abi::MIN_READ_BUFFER];
        let len = self.transport.recv(&mut request).unwrap();
        let handled = self.fs.handle(&request[..len], &mut self.buffers, &self.transport);
        if handled == Handled::Reply {
            self.transport.send(&[&self.buffers.reply]).unwrap();
        }
        (handled, unique)
    }

    /// The reply to a request, waiting for the fetcher when it parked.
    fn reply(&self, unique: u64) -> FakeReply {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Some(reply) = self.kernel.reply(unique) {
                return reply;
            }
            assert!(Instant::now() < deadline, "request {unique} was not answered");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn lookup(&mut self, parent: u64, name: &str) -> Result<Entry, i32> {
        let mut body = name.as_bytes().to_vec();
        body.push(0);
        let (handled, unique) = self.send(Opcode::Lookup, parent, &body);
        assert_eq!(handled, Handled::Reply);
        let reply = self.reply(unique);
        if reply.header.error == 0 {
            Ok(Entry::parse(&reply.payload))
        } else {
            Err(reply.header.error)
        }
    }

    fn view(&mut self) -> u64 {
        self.lookup(abi::ROOT_ID, &VIEW.to_string()).unwrap().nodeid
    }

    fn walk(&mut self, commit: &Commit, path: &str) -> Entry {
        let view = self.view();
        let mut entry = self.lookup(view, &commit.id.to_string()).unwrap();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            entry = self.lookup(entry.nodeid, name).unwrap();
        }
        entry
    }

    /// Read a whole file: whether its READ parked, and the bytes.
    fn read_file(&mut self, commit: &Commit, path: &str) -> (Handled, Vec<u8>) {
        let entry = self.walk(commit, path);
        let size = u32::try_from(entry.attr.size).unwrap() + 100;
        let (handled, unique) = self.send(Opcode::Read, entry.nodeid, &read_in(0, size));
        let reply = self.reply(unique);
        assert_eq!(reply.header.error, 0, "{path}");
        (handled, reply.payload)
    }

    fn count(&self, counter: Counter) -> u64 {
        self.counters.get(counter)
    }

    fn calls(&self) -> (usize, usize, usize, usize) {
        let calls = self.upstream.calls();
        let of = |want: fn(&Call) -> bool| calls.iter().filter(|call| want(call)).count();
        (
            of(|call| matches!(call, Call::Resolve(_))),
            of(|call| matches!(call, Call::GetTrees(_))),
            of(|call| matches!(call, Call::GetBlobs(_))),
            of(|call| matches!(call, Call::GetSegments(..))),
        )
    }

    /// Wait until no transfer of the fetcher runs: what it fetched is
    /// then committed to the node's stores.
    fn settle(&self) {
        let deadline = Instant::now() + DEADLINE;
        while self.fetcher.transfers_in_flight() > 0 {
            assert!(Instant::now() < deadline, "a transfer did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn file_paths(commit: &Commit) -> Vec<String> {
        commit
            .paths
            .iter()
            .filter(|(_, expected)| expected.content.is_some())
            .map(|(path, _)| String::from_utf8(path.clone()).unwrap())
            .filter(|path| path != "link")
            .collect()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.upstream.resume();
        self.fetcher.shutdown();
        let deadline = Instant::now() + DEADLINE;
        while self.fetcher.transfers_in_flight() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.state.quiesce();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn ensure_snapshot_fetches_the_closure_once_pins_and_shows_the_commit() {
    let mut node = Node::new("ensure", 3, 4, FetchConfig::default());
    let (one, two) = (node.one.clone(), node.two.clone());
    let view = node.view();
    // Before: the commit is absent, and not cached as absent.
    assert_eq!(node.lookup(view, &one.id.to_string()), Err(-Errno::ENOENT.0));

    // With the root tree known: one closure delta, nothing else.
    let SnapfsReply::Snapshot { root_tree, net_requests, trees_fetched, pin } =
        node.ensure(&one, Some(one.root))
    else {
        panic!("not a snapshot reply");
    };
    assert_eq!((root_tree, net_requests), (one.root, 1));
    // The root tree and one tree per directory.
    assert_eq!(trees_fetched, 4);
    assert_ne!(pin, 0);
    assert_eq!(node.calls(), (0, 1, 0, 0));
    assert_eq!(node.state.pins.live(Instant::now()), [one.id]);

    // Now the directory is there, with the attributes of the contract.
    let root = node.lookup(view, &one.id.to_string()).unwrap();
    root.attr.assert_is(&one.stat(""), "commit root");
    let file = node.walk(&one, "d01/f02.txt");
    file.attr.assert_is(&one.stat("d01/f02.txt"), "d01/f02.txt");

    // Again: one local round trip, no request, another pin.
    let SnapfsReply::Snapshot { net_requests, trees_fetched, pin: second, .. } =
        node.ensure(&one, None)
    else {
        panic!("not a snapshot reply");
    };
    assert_eq!((net_requests, trees_fetched), (0, 0));
    assert_ne!(second, pin);
    assert_eq!(node.calls(), (0, 1, 0, 0));
    assert_eq!(node.state.pins.len(Instant::now()), 2);

    // Without the root tree: a resolve and a closure delta, at most two.
    let SnapfsReply::Snapshot { net_requests, pin: third, .. } = node.ensure(&two, None) else {
        panic!("not a snapshot reply");
    };
    assert_eq!(net_requests, 2);
    assert_eq!(node.calls(), (1, 2, 0, 0));
    assert_eq!(node.count(Counter::FetchRequests), 3);

    // The pins are released one by one; an unknown pin is ignored.
    for pin in [pin, second, third, 999] {
        assert_eq!(handle(&node.state, &SnapfsRequest::Unpin { pin }), Ok(SnapfsReply::Done));
    }
    assert_eq!(node.state.pins.len(Instant::now()), 0);

    // Every request left one event that names it.
    let events: Vec<_> =
        node.events.events().into_iter().filter(|event| event.op == op::CONTROL_REQUEST).collect();
    let names: Vec<&str> =
        events.iter().map(|event| event.fields["request"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "ensure_snapshot",
            "ensure_snapshot",
            "ensure_snapshot",
            "unpin",
            "unpin",
            "unpin",
            "unpin"
        ]
    );
    assert_eq!(events[0].commit.as_deref(), Some(one.id.to_string().as_str()));
    assert_eq!(events[0].counters["fetch.requests"], 1);
    assert_eq!(events[0].counters["fetch.tree.count"], 4);
    assert!(events[1].counters.is_empty());
    assert!(events.iter().all(|event| event.process == "snapfs" && event.outcome == Outcome::Ok));
}

#[test]
fn a_failed_ensure_snapshot_leaves_no_pin_and_says_why() {
    let node = Node::new("refuse", 1, 1, FetchConfig::default());
    let request = |view: View, commit: Oid| {
        SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
            view,
            commit,
            root_tree: None,
            timeout_ms: 5_000,
        })
    };

    // A view of another stat contract is not served by this build.
    let other = View { contract: VIEW.contract + 1, ..VIEW };
    let error = handle(&node.state, &request(other, node.one.id)).unwrap_err();
    assert_eq!(
        (error.kind, error.code.as_str()),
        (ErrorKind::Unsupported, "snapfs.view_unsupported")
    );
    assert_eq!(node.upstream.request_count(), 0);

    // A commit the server does not know.
    let error = handle(&node.state, &request(VIEW, Oid::from_bytes([0xee; 20]))).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Missing, "{error}");

    // A server that is down, with the widest bound a caller can state.
    node.upstream.inject(hr_fetch::fake::Fault::Down);
    let wide = SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
        view: VIEW,
        commit: node.one.id,
        root_tree: Some(node.one.root),
        timeout_ms: u64::MAX,
    });
    let error = handle(&node.state, &wide).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable, "{error}");
    node.upstream.clear_faults();

    assert_eq!(node.state.pins.len(Instant::now()), 0);
    let failed: Vec<_> = node
        .events
        .events()
        .into_iter()
        .filter(|event| event.op == op::CONTROL_REQUEST && event.outcome == Outcome::Error)
        .collect();
    assert_eq!(failed.len(), 3);
    assert_eq!(failed[0].error.as_ref().unwrap().code, "snapfs.view_unsupported");

    // Nothing is remembered about a failure: the same call works now.
    assert!(matches!(
        handle(&node.state, &wide),
        Ok(SnapfsReply::Snapshot { net_requests: 1, .. })
    ));
}

#[test]
fn a_snapshot_is_entered_in_the_node_table_or_refused_when_it_has_no_room() {
    let node = Node::new("area", 1, 1, FetchConfig::default());
    let nodes = &node.fs.deps().nodes;
    let request = |uid: u32| {
        SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
            view: View { uid, ..VIEW },
            commit: node.one.id,
            root_tree: Some(node.one.root),
            timeout_ms: 5_000,
        })
    };
    // The table holds one entry per view and commit. It is made by the
    // call, before the kernel has asked for anything.
    for uid in 0..SNAPSHOTS {
        assert!(nodes.find_snapshot(View { uid, ..VIEW }, &node.one.id).is_none());
        handle(&node.state, &request(uid)).unwrap();
        assert!(nodes.find_snapshot(View { uid, ..VIEW }, &node.one.id).is_some());
    }
    assert_eq!(node.kernel.pending() + node.kernel.in_flight() + node.kernel.reply_count(), 0);
    assert_eq!(node.upstream.request_count(), 1);

    // An area with no room refuses the snapshot here, where the caller
    // can act on it, and keeps no pin for it.
    let error = handle(&node.state, &request(SNAPSHOTS)).unwrap_err();
    assert_eq!((error.kind, error.code.as_str()), (ErrorKind::Refused, "snapfs.node_table_full"));
    assert_eq!(node.state.pins.len(Instant::now()), SNAPSHOTS as usize);
    // The views it holds are served as before.
    assert!(matches!(
        handle(&node.state, &request(0)),
        Ok(SnapfsReply::Snapshot { net_requests: 0, .. })
    ));
}

#[test]
fn a_read_of_an_absent_blob_parks_and_the_fetcher_completes_it() {
    let mut node = Node::new("miss", 2, 3, FetchConfig::default());
    let one = node.one.clone();
    node.ensure(&one, Some(one.root));
    assert_eq!(node.fs.deps().blobs.stats().frames, 0);

    // The first READ finds no blob: it parks, its thread is free, and
    // the fetcher answers it on the descriptor it came from.
    let (handled, content) = node.read_file(&one, "d00/f01.txt");
    assert_eq!(handled, Handled::Parked);
    assert_eq!(&content, one.at("d00/f01.txt").content.as_ref().unwrap());
    assert_eq!(node.count(Counter::SnapfsMissParked), 1);
    assert_eq!(node.calls(), (0, 1, 1, 0));

    // Its neighbours came with it: the same directory, then the sibling.
    node.settle();
    for path in Node::file_paths(&one) {
        let (handled, content) = node.read_file(&one, &path);
        assert_eq!(&content, one.at(&path).content.as_ref().unwrap(), "{path}");
        if path.starts_with('d') {
            assert_eq!(handled, Handled::Reply, "{path}");
        }
    }

    // A symbolic link whose blob is absent parks the same way.
    let link = node.walk(&one, "link");
    let (_, unique) = node.send(Opcode::Readlink, link.nodeid, &[]);
    assert_eq!(node.reply(unique).payload, b"d00/f00.txt");
    assert_eq!(node.count(Counter::SnapfsEio), 0);
    assert_eq!(node.count(Counter::SnapfsMissTimeouts), 0);
    assert_eq!(node.calls().3, 0);
}

#[test]
fn thirty_three_miss_batches_of_one_commit_make_one_segment_stream() {
    // One blob per batch, so that every miss is a batch of its own.
    let fetch = FetchConfig { neighbour_max_blobs: 1, ..FetchConfig::default() };
    let batches = fetch.bulk_after_batches as usize;
    let mut node = Node::new("bulk", 8, 6, fetch);
    let one = node.one.clone();
    node.ensure(&one, Some(one.root));
    let paths: Vec<String> =
        Node::file_paths(&one).into_iter().filter(|path| path.starts_with('d')).collect();
    assert!(paths.len() > batches + 8);

    for (index, path) in paths.iter().enumerate() {
        let (_, content) = node.read_file(&one, path);
        assert_eq!(&content, one.at(path).content.as_ref().unwrap(), "{path}");
        let (_, _, blobs, segments) = node.calls();
        if index < batches {
            assert_eq!((blobs, segments), (index + 1, 0), "read {index}");
        } else {
            // The batch that would be one too many is not sent: the
            // commit moves to one segment stream, and stays there.
            assert_eq!((blobs, segments), (batches, 1), "read {index}");
        }
    }
    assert_eq!(node.count(Counter::FetchBulkSwitches), 1);
    assert_eq!(node.count(Counter::FetchSegmentCalls), 1);
    assert_eq!(node.count(Counter::SnapfsEio), 0);
    // B-MISS-REQUESTS counts these: 32 batches and one stream, beside
    // the closure delta.
    assert_eq!(node.count(Counter::FetchRequests), batches as u64 + 2);
}

#[test]
fn prefetch_makes_every_blob_present() {
    let mut node = Node::new("prefetch", 4, 5, FetchConfig::default());
    let one = node.one.clone();
    // The commit is new to the node: the prefetch ensures its trees.
    let reply = handle(&node.state, &SnapfsRequest::PrefetchBlobs { commit: one.id }).unwrap();
    let SnapfsReply::Prefetched { net_requests, blobs_fetched, wire_bytes } = reply else {
        panic!("not a prefetch reply");
    };
    let unique: BTreeSet<&Vec<u8>> =
        one.paths.values().filter_map(|expected| expected.content.as_ref()).collect();
    assert_eq!(blobs_fetched, unique.len() as u64);
    assert!(wire_bytes > 0);
    // A resolve, a closure delta and one segment stream.
    assert_eq!(net_requests, 3);
    assert_eq!(node.calls(), (1, 1, 0, 1));

    // Nothing parks any more, and nothing is asked of the server.
    node.ensure(&one, None);
    for path in Node::file_paths(&one) {
        let (handled, content) = node.read_file(&one, &path);
        assert_eq!(handled, Handled::Reply, "{path}");
        assert_eq!(&content, one.at(&path).content.as_ref().unwrap(), "{path}");
    }
    assert_eq!(node.count(Counter::SnapfsMissParked), 0);
    assert_eq!(node.upstream.request_count(), 3);

    let event = node
        .events
        .events()
        .into_iter()
        .find(|event| {
            event.op == op::CONTROL_REQUEST && event.fields["request"] == "prefetch_blobs"
        })
        .unwrap();
    assert_eq!(event.counters["fetch.requests"], 3);
    assert_eq!(event.counters["fetch.blob.count"], unique.len() as u64);
}

#[test]
fn stats_name_every_counter_the_gauges_and_the_holder() {
    let mut node = Node::new("stats", 2, 2, FetchConfig::default());
    let one = node.one.clone();
    let SnapfsReply::Snapshot { pin, .. } = node.ensure(&one, Some(one.root)) else {
        panic!("not a snapshot reply");
    };
    node.read_file(&one, "d00/f00.txt");
    node.settle();

    let SnapfsReply::Stats { processes, gauges } =
        handle(&node.state, &SnapfsRequest::Stats).unwrap()
    else {
        panic!("not a stats reply");
    };
    assert_eq!(processes.len(), 2);
    let (own, holder) = (&processes[0], &processes[1]);
    assert_eq!((own.process.as_str(), own.up), ("snapfs", true));
    // Every counter of the registry, zeros included, and the derived sum.
    for counter in Counter::ALL {
        assert_eq!(own.counters[counter.name()], node.count(*counter), "{counter}");
    }
    assert_eq!(own.counters.len(), Counter::ALL.len() + 1);
    assert_eq!(own.counters["snapfs.roundtrips"], node.counters.snapfs_roundtrips());
    assert!(own.counters["snapfs.roundtrips"] >= 4);
    assert_eq!(own.counters["snapfs.miss.parked"], 1);
    assert_eq!(own.counters["create.count"], 0);

    assert_eq!((holder.process.as_str(), holder.up), ("hr-holder", true));
    assert_eq!(holder.counters["holder.handovers"], 3);

    let deps = node.fs.deps();
    let names: Vec<&str> = gauges.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "snapfs.nodes",
            "snapfs.nodes.dead",
            "snapfs.nodes.reserve_bytes",
            "snapfs.nodes.table_bytes",
            "snapfs.pins",
            "store.blobs",
            "store.bytes",
            "store.trees",
        ]
    );
    // The view, the commit root, one directory and one file.
    assert_eq!(gauges["snapfs.nodes"], 4);
    assert_eq!(gauges["snapfs.nodes"], deps.nodes.len());
    assert_eq!(gauges["snapfs.nodes.reserve_bytes"], (TABLE_WORDS * 8) as u64);
    assert_eq!(gauges["snapfs.pins"], 1);
    assert_eq!(gauges["store.trees"], 3);
    assert_eq!(gauges["store.blobs"], deps.blobs.stats().frames);
    assert!(gauges["store.blobs"] >= 1);
    assert_eq!(gauges["store.bytes"], deps.trees.stats().bytes + deps.blobs.stats().file_bytes);

    // A holder that does not answer is reported as down, with nothing.
    *node.holder.down.lock().unwrap() = true;
    handle(&node.state, &SnapfsRequest::Unpin { pin }).unwrap();
    let SnapfsReply::Stats { processes, gauges } =
        handle(&node.state, &SnapfsRequest::Stats).unwrap()
    else {
        panic!("not a stats reply");
    };
    assert!(!processes[1].up && processes[1].counters.is_empty());
    assert_eq!(gauges["snapfs.pins"], 0);
}

#[test]
fn hello_states_the_session_and_collect_is_refused_until_the_store_can_drop() {
    let node = Node::new("hello", 1, 1, FetchConfig::default());
    assert_eq!(
        handle(&node.state, &SnapfsRequest::Hello),
        Ok(SnapfsReply::Hello {
            api_version: hr_api::control::CONTROL_API_VERSION,
            session: 7,
            store_format: hr_store::FORMAT_VERSION,
            fuse_minor: negotiated().minor,
            fuse_flags: negotiated().flags,
        })
    );
    let error = handle(&node.state, &SnapfsRequest::Collect { live: Vec::new() }).unwrap_err();
    assert_eq!(
        (error.kind, error.code.as_str()),
        (ErrorKind::NotImplemented, "snapfs.collect.not_implemented")
    );
    // Nothing was dropped and nothing is collecting.
    assert!(node.state.pins.live(Instant::now()).is_empty());
}

#[test]
fn a_create_at_a_commit_that_is_not_live_keeps_it_through_a_collection() {
    let node = Node::new("race", 2, 2, FetchConfig::default());
    let one = node.one.clone();
    // A collection begins with the agent's list of live commits, which
    // does not name the commit: its create has not begun.
    node.state.pins.begin_collection(Instant::now());
    assert!(node.state.pins.live(Instant::now()).is_empty());

    // The create's EnsureSnapshot: held inside the closure delta.
    node.upstream.pause();
    let ensuring = {
        let state = Arc::clone(&node.state);
        let request = SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
            view: VIEW,
            commit: one.id,
            root_tree: Some(one.root),
            timeout_ms: 30_000,
        });
        std::thread::spawn(move || handle(&state, &request).unwrap())
    };
    assert!(node.upstream.wait_for_requests(1, DEADLINE));
    // While the trees are on their way the commit is already pinned, and
    // the fetcher names its root: a drop decided now keeps both.
    assert_eq!(node.state.pins.live(Instant::now()), [one.id]);
    assert_eq!(node.fetcher.roots_in_use(), [one.root]);
    node.upstream.resume();
    let SnapfsReply::Snapshot { pin, .. } = ensuring.join().unwrap() else {
        panic!("not a snapshot reply");
    };
    // One pin: the guard of the fetch was replaced by the caller's.
    assert_eq!(node.state.pins.len(Instant::now()), 1);
    assert!(node.fetcher.roots_in_use().is_empty());

    // The agent wrote its record and released the pin. The collection's
    // list is older than the record: the pin's commit stays live for it.
    handle(&node.state, &SnapfsRequest::Unpin { pin }).unwrap();
    assert_eq!(node.state.pins.len(Instant::now()), 0);
    assert_eq!(node.state.pins.live(Instant::now()), [one.id]);

    // A create that fails releases its pin, and its commit stays live
    // for the collection all the same.
    let unknown = Oid::from_bytes([0xee; 20]);
    let failing = SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
        view: VIEW,
        commit: unknown,
        root_tree: None,
        timeout_ms: 5_000,
    });
    handle(&node.state, &failing).unwrap_err();
    assert_eq!(node.state.pins.live(Instant::now()), [one.id, unknown]);

    node.state.pins.end_collection();
    assert!(node.state.pins.live(Instant::now()).is_empty());
}

#[test]
fn the_forgets_the_holder_kept_are_applied_before_serving() {
    let mut node = Node::new("forgets", 2, 2, FetchConfig::default());
    let one = node.one.clone();
    node.ensure(&one, Some(one.root));
    let first = node.walk(&one, "d00/f00.txt").nodeid;
    let second = node.walk(&one, "d01/f01.txt").nodeid;
    let dir = node.walk(&one, "d01").nodeid;
    let nodes = node.fs.deps().nodes.len();
    let replies = node.kernel.reply_count();

    // What the kernel sent while no snapfs was attached: a FORGET, a
    // BATCH_FORGET, and, were the holder wrong, a request.
    let forget = request_bytes(Opcode::Forget, 0, first, &1u64.to_le_bytes());
    let mut batch = 2u32.to_le_bytes().to_vec();
    batch.extend_from_slice(&[0; 4]);
    for (ino, count) in [(second, 1u64), (dir, 1)] {
        batch.extend_from_slice(&ino.to_le_bytes());
        batch.extend_from_slice(&count.to_le_bytes());
    }
    let batch = request_bytes(Opcode::BatchForget, 0, 0, &batch);
    let stray = request_bytes(Opcode::Getattr, 99, first, &[0; 16]);
    let applied = apply_forgets(&node.fs, &[forget, stray, batch, vec![1, 2, 3]], &node.transport);

    assert_eq!(applied, 2);
    assert_eq!(node.count(Counter::SnapfsForget), 2);
    assert_eq!(node.count(Counter::SnapfsGetattr), 0);
    // d01 was looked up twice and forgotten once; the two files are dead.
    assert_eq!(node.fs.deps().nodes.len(), nodes - 2);
    assert_eq!(node.fs.deps().nodes.dead(), 2);
    // Nothing was written to the kernel.
    assert_eq!(node.kernel.reply_count(), replies);
}

/// The control socket of a node, served, and what the test needs to act
/// as the daemon's main thread.
struct Socket {
    path: PathBuf,
    server: ControlServer,
    drained: mpsc::Receiver<()>,
}

impl Socket {
    fn serve(node: &Node) -> Socket {
        let path = node.dir.join("snapfs.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (tell, drained) = mpsc::channel();
        let tell = Mutex::new(tell);
        let server = ControlServer::start(
            listener,
            Arc::clone(&node.state),
            Box::new(move || {
                let _ = tell.lock().unwrap().send(());
            }),
        )
        .unwrap();
        Socket { path, server, drained }
    }

    fn connect(&self) -> UnixStream {
        let stream = UnixStream::connect(&self.path).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        stream
    }
}

#[test]
fn the_socket_serves_each_connection_on_its_own_thread() {
    let node = Node::new("socket", 2, 2, FetchConfig::default());
    let socket = Socket::serve(&node);
    let mut first = socket.connect();
    let hello: SnapfsReply = call(&mut first, &SnapfsRequest::Hello).unwrap();
    assert!(matches!(hello, SnapfsReply::Hello { session: 7, .. }));

    // A call that waits for the server does not hold the socket: a
    // second connection is answered meanwhile.
    node.upstream.pause();
    let slow = {
        let mut stream = socket.connect();
        let request = SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
            view: VIEW,
            commit: node.one.id,
            root_tree: Some(node.one.root),
            timeout_ms: 30_000,
        });
        std::thread::spawn(move || call::<_, SnapfsReply>(&mut stream, &request))
    };
    assert!(node.upstream.wait_for_requests(1, DEADLINE));
    let stats: SnapfsReply = call(&mut first, &SnapfsRequest::Stats).unwrap();
    let SnapfsReply::Stats { gauges, .. } = stats else { panic!("not a stats reply") };
    assert_eq!(gauges["snapfs.pins"], 1);
    node.upstream.resume();
    assert!(matches!(slow.join().unwrap(), Ok(SnapfsReply::Snapshot { net_requests: 1, .. })));

    // A request that fails comes back as an error frame, and the
    // connection stays usable.
    let error = call::<_, SnapfsReply>(&mut first, &SnapfsRequest::Collect { live: Vec::new() })
        .unwrap_err();
    assert_eq!((error.kind(), error.code()), (ErrorKind::NotImplemented, "control.remote"));
    assert_eq!(
        call::<_, SnapfsReply>(&mut first, &SnapfsRequest::Unpin { pin: 1 }).unwrap(),
        SnapfsReply::Done
    );

    // Closing the server ends the idle connection and the accept thread.
    assert_eq!(socket.server.finish(DEADLINE), 0);
    assert!(socket.drained.try_recv().is_err());
}

#[test]
fn a_drain_writes_no_reply_and_hands_the_ages_to_the_holder() {
    const READS: usize = 1_000;
    let mut node = Node::new("drain", 10, 10, FetchConfig::default());
    let one = node.one.clone();
    node.ensure(&one, Some(one.root));
    let socket = Socket::serve(&node);

    // 1,000 READs of 100 absent files, parked while the server is slow.
    node.upstream.pause();
    let files: Vec<u64> = Node::file_paths(&one)
        .iter()
        .filter(|path| path.starts_with('d'))
        .map(|path| node.walk(&one, path).nodeid)
        .collect();
    assert_eq!(files.len(), 100);
    let began = Instant::now();
    let mut keys = BTreeSet::new();
    for index in 0..READS {
        let ino = files[index % files.len()];
        let (handled, unique) = node.send(Opcode::Read, ino, &read_in((index / 100) as u64, 512));
        assert_eq!(handled, Handled::Parked);
        keys.insert(abi::request_key(unique));
    }
    assert_eq!(keys.len(), READS);
    assert_eq!(node.count(Counter::SnapfsMissParked), READS as u64);
    let (replies, in_flight) = (node.kernel.reply_count(), node.kernel.in_flight());
    assert_eq!(in_flight, READS);

    // The agent asks for a drain and gets its answer; only then does
    // the daemon hear of it.
    let mut agent = socket.connect();
    let mut other = socket.connect();
    assert_eq!(
        call::<_, SnapfsReply>(&mut agent, &SnapfsRequest::Drain).unwrap(),
        SnapfsReply::Done
    );
    socket.drained.recv_timeout(DEADLINE).unwrap();
    assert!(node.state.is_draining());

    // Every further call is refused, on every connection.
    let refused = call::<_, SnapfsReply>(&mut other, &SnapfsRequest::Hello).unwrap_err();
    let hr_api::control::ClientError::Frame(hr_common::frame::FrameError::Remote(info)) = refused
    else {
        panic!("not a remote error: {refused}");
    };
    assert_eq!((info.kind, info.code.as_str()), (ErrorKind::Unavailable, "snapfs.draining"));
    let direct = handle(&node.state, &SnapfsRequest::Stats).unwrap_err();
    assert_eq!(direct.code, "snapfs.draining");

    // What the daemon's main thread does next: steps 2 and 3.
    let sent = drain(&node.fs, &node.fetcher, node.holder.as_ref(), Instant::now()).unwrap();
    assert_eq!(sent, READS);

    // No reply was written: every READ is still in flight in the
    // kernel, for the holder's resend to return to the next snapfs.
    assert_eq!(node.kernel.reply_count(), replies);
    assert_eq!(node.kernel.in_flight(), READS);
    assert_eq!(node.count(Counter::SnapfsMissAbandoned), READS as u64);
    assert_eq!(node.count(Counter::SnapfsEio), 0);
    assert_eq!(node.count(Counter::SnapfsMissTimeouts), 0);

    // The holder got the age of every READ, then the release.
    let told = node.holder.told.lock().unwrap().clone();
    let [Told::Ages(ages), Told::Release] = told.as_slice() else {
        panic!("the holder was told {} things", told.len());
    };
    assert_eq!(ages.iter().map(|age| age.key).collect::<BTreeSet<u64>>(), keys);
    let waited = u32::try_from(began.elapsed().as_millis()).unwrap();
    assert!(ages.iter().all(|age| age.age_ms <= waited));
    assert!(node.fs.parked_ages(Instant::now()).is_empty());

    // A READ that a request thread still reads before the exit is
    // abandoned at once: nothing is written for it either.
    let (handled, late) = node.send(Opcode::Read, files[0], &read_in(0, 512));
    assert_eq!(handled, Handled::Parked);
    assert!(node.kernel.reply(late).is_none());
    assert_eq!(node.count(Counter::SnapfsMissAbandoned), READS as u64 + 1);

    // The connections end: the one that drained after its reply, the
    // other when the server finishes.
    assert_eq!(socket.server.finish(DEADLINE), 0);
    let mut rest = Vec::new();
    assert_eq!(std::io::Read::read_to_end(&mut other, &mut rest).unwrap(), 0);
    assert!(call::<_, SnapfsReply>(&mut agent, &SnapfsRequest::Hello).is_err());
    let _ = node.mem;
}

#[test]
fn a_blob_the_server_lost_is_an_error_that_is_not_remembered() {
    let mut node = Node::new("eio", 1, 2, FetchConfig::default());
    let one = node.one.clone();
    node.ensure(&one, Some(one.root));
    let entry = node.walk(&one, "d00/f00.txt");
    let content = one.at("d00/f00.txt").content.clone().unwrap();
    let id = hr_store::content_id_of(&ContentId::Blob(Oid::ZERO), &content);

    node.upstream.inject(hr_fetch::fake::Fault::MissingBlob(id));
    let (handled, unique) = node.send(Opcode::Read, entry.nodeid, &read_in(0, 4096));
    assert_eq!(handled, Handled::Parked);
    assert_eq!(node.reply(unique).header.error, -Errno::EIO.0);
    assert_eq!(node.count(Counter::SnapfsEio), 1);

    // The next read asks again, and gets the bytes.
    node.upstream.clear_faults();
    node.settle();
    let (_, unique) = node.send(Opcode::Read, entry.nodeid, &read_in(0, 4096));
    let reply = node.reply(unique);
    assert_eq!((reply.header.error, &reply.payload), (0, &content));
}
