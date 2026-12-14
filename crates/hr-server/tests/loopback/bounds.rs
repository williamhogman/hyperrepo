//! The bounds the server keeps: what one commit, one upstream and one
//! node can cost it, and that every other call is answered meanwhile.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hr_api::event::op;
use hr_core::Oid;
use hr_proto::v1::hyperrepo_client::HyperrepoClient;
use hr_proto::v1::{
    BlobBatch, GetSegmentsRequest, GetTreesRequest, IngestState, LeaseState, ResolveRefRequest,
    SegmentMode,
};
use hr_server::ServerError;
use tonic::codegen::tokio_stream;
use tonic::transport::Channel;
use tonic::{Code, Status};

use crate::calls::noise;
use crate::support::{
    GIT_ATTR_NEVER, GIT_ATTR_SLOW, Objects, REPOSITORY, Rig, decode_frames, oid_of, versioned,
};

/// A tree `levels` directories deep in which every directory names the
/// one below it under each of `names`: `levels` + 1 trees, and as many
/// paths to `leaf` as `names` has entries to the power of `levels`.
fn shared(objects: &Objects<'_>, leaf: (&'static str, Oid), names: &[&str], levels: usize) -> Oid {
    let mut tree = objects.tree(&[(leaf.0, b"leaf".to_vec(), leaf.1)]);
    for _ in 0..levels {
        let entries: Vec<_> =
            names.iter().map(|name| ("40000", name.as_bytes().to_vec(), tree)).collect();
        tree = objects.tree(&entries);
    }
    tree
}

/// Git stores a subtree once however many names lead to it. Forty
/// directories that each name the next one twice are 41 trees and 2^40
/// paths. Stock git lists and fetches such a commit by object, and so
/// does the server: the attribute check has no path to ask about (the
/// leaf is a symlink) and walks each directory once, and a closure
/// delta visits each tree once. Walked by path, either would not end.
#[test]
fn a_commit_of_few_objects_and_many_paths_is_ingested_and_served_by_tree() {
    let rig = Rig::new(81, 12, 2);
    let up = &rig.upstream;
    let objects = Objects::new(&rig);
    let tree = shared(&objects, ("120000", objects.blob(b"target")), &["a", "b"], 40);
    let commit = objects.commit(&tree, &[], "forty levels");
    objects.set_ref("refs/heads/forty", &commit);
    // The same shape with another leaf, as its child.
    let other = shared(&objects, ("120000", objects.blob(b"elsewhere")), &["a", "b"], 40);
    let child = objects.commit(&other, &[commit], "forty levels, another leaf");
    objects.set_ref("refs/heads/forty-child", &child);
    assert_eq!(up.git(&["rev-list", "--objects", &commit.to_string()]).lines().count(), 43);

    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let main_root = up.tree_of(&up.rev("main"));
    let started = Instant::now();
    for (commit, root) in [(commit, tree), (child, other)] {
        let item = running.resolve(&[], &[commit], true).items.remove(0);
        assert_eq!(item.state, IngestState::Ingested as i32, "{}", item.refusal);
        assert_eq!(oid_of(&item.root_tree), root);
        assert_eq!(rig.ingests().pop().unwrap().fields["attribute_paths"], 0);
    }
    // The whole closure, a delta against a root that shares nothing,
    // and a delta against the parent: 41 records each, every tree once.
    for (root, haves, named) in [
        (tree, vec![], Some(commit)),
        (tree, vec![main_root], Some(commit)),
        (other, vec![tree], Some(child)),
        (other, vec![main_root, tree], None),
    ] {
        let answer = running.trees(&root, &haves, named.as_ref());
        assert_eq!(answer.records.len(), 41, "{} have root(s)", haves.len());
        let mut trees = answer.trees();
        trees.sort_unstable();
        trees.dedup();
        assert_eq!(trees.len(), 41, "a tree was sent twice");
    }
    let frames = running.segments(&other, &[tree], SegmentMode::Delta);
    assert_eq!(decode_frames(&frames.bytes).len(), 1, "the one leaf that differs");
    // Generous: by path each of these steps is 2^40 visits.
    assert!(started.elapsed() < Duration::from_secs(120), "{:?}", started.elapsed());

    // A push to the watched branch is published as ever.
    up.commit_file("pushed.txt", b"pushed\n", "a push to main");
    assert_eq!(running.poll(), 1);
}

/// A commit with more paths to ask git about than the attribute check
/// reads tree entries is refused, with the reason, and the refusal is
/// stored like any other: the commit costs the server one bounded walk,
/// once. Ingest goes on behind it.
#[test]
fn a_commit_with_more_paths_than_the_check_reads_is_refused_once() {
    let rig = Rig::new(82, 12, 2);
    let up = &rig.upstream;
    let objects = Objects::new(&rig);
    // Ten objects, 4^8 = 65,536 regular files.
    let tree = shared(&objects, ("100644", objects.blob(b"one file\n")), &["a", "b", "c", "d"], 8);
    let wide = objects.commit(&tree, &[], "few objects, many paths");
    objects.set_ref("refs/heads/wide", &wide);
    assert_eq!(up.git(&["rev-list", "--objects", &wide.to_string()]).lines().count(), 11);

    let mut options = rig.options(&["refs/heads/main", "refs/heads/wide"]);
    options.limits.check.entries = 5_000;
    let running = rig.start_with(options.clone());
    let started = Instant::now();
    // Both branches are watched; only main is announced.
    assert_eq!(running.poll(), 1);
    assert!(started.elapsed() < Duration::from_secs(60), "{:?}", started.elapsed());
    assert!(!running.server().refs().tips().contains_key("refs/heads/wide"));
    let item = running.resolve(&["refs/heads/wide"], &[], false).items.remove(0);
    assert_eq!(item.state, IngestState::Refused as i32);
    assert!(item.root_tree.is_empty());
    assert!(item.refusal.contains("its attributes were not judged"), "{}", item.refusal);
    assert!(item.refusal.contains("5000 tree entries"), "{}", item.refusal);
    let refused = running.try_trees(&tree, &[], Some(&wide)).map(|_| ()).unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
    let event = rig.ingests().into_iter().find(|event| event.fields["refused"] == true).unwrap();
    assert_eq!(event.commit.as_deref(), Some(wide.to_string().as_str()));
    assert_eq!(event.fields["attribute_paths"], 0, "git was not asked");

    // The refusal is stored: the watched ref that still names the
    // commit is not ingested again, by a pass or after a restart.
    let ingests = rig.ingests().len();
    assert_eq!(running.poll(), 0);
    running.stop();
    let running = rig.start_with(options);
    assert_eq!(running.poll(), 0);
    let again = running.resolve(&[], &[wide], true).items.remove(0);
    assert_eq!(again.state, IngestState::Refused as i32);
    assert_eq!(again.refusal, item.refusal);
    assert_eq!(rig.ingests().len(), ingests, "a refused commit was ingested again");

    // Ingest goes on: a push to main, and a commit asked for by id.
    up.git(&["checkout", "-q", "-b", "side", "main"]);
    let side = up.commit_file("side/work.txt", b"work\n", "work on a side branch");
    up.git(&["checkout", "-q", "main"]);
    up.commit_file("pushed.txt", b"pushed\n", "a push to main");
    assert_eq!(running.poll(), 1);
    let item = running.resolve(&[], &[side], true).items.remove(0);
    assert_eq!(item.state, IngestState::Ingested as i32, "{}", item.refusal);
}

/// A `git check-attr` that does not answer within its limit is stopped
/// and the commit is refused, with the reason: its attributes were not
/// judged, so it is never called mountable. The refusal is stored; the
/// commit table is derived, and a server started without it judges
/// again.
#[test]
fn a_check_git_does_not_answer_in_time_refuses_the_commit() {
    let rig = Rig::new(83, 12, 2);
    let up = &rig.upstream;
    let main = up.rev("main");
    let mut options = rig.options(&["refs/heads/main"]);
    options.git = GIT_ATTR_NEVER.into();
    options.limits.check.time = Duration::from_millis(500);
    let running = rig.start_with(options);
    let started = Instant::now();
    // The first commit of a store asks about every file.
    assert_eq!(running.poll(), 0, "a commit that was not judged is not announced");
    assert!(started.elapsed() < Duration::from_secs(60), "{:?}", started.elapsed());
    let item = running.resolve(&[], &[main], true).items.remove(0);
    assert_eq!(item.state, IngestState::Refused as i32);
    let regular = up.closure(&up.tree_of(&main)).regular;
    let reason = format!("git check-attr did not answer for {regular} path(s) within 0.5 s");
    assert!(item.refusal.contains(&reason), "{}", item.refusal);
    assert_eq!(rig.ingests().len(), 1, "the verdict is stored: one ingest");
    running.stop();

    // With a git that answers, the stored verdict still stands.
    let options = rig.options(&["refs/heads/main"]);
    let running = rig.start_with(options.clone());
    assert_eq!(running.poll(), 0);
    let stored = running.resolve(&[], &[main], true).items.remove(0);
    assert_eq!(stored.refusal, item.refusal);
    assert_eq!(rig.ingests().len(), 1);
    running.stop();
    // Without the commit table the commit is judged again, and passes.
    std::fs::remove_file(rig.state_dir().join("commits")).unwrap();
    let running = rig.start_with(options);
    assert_eq!(running.poll(), 1);
    let judged = running.resolve(&[], &[main], false).items.remove(0);
    assert_eq!(judged.state, IngestState::Ingested as i32, "{}", judged.refusal);
}

/// A listener that takes connections and says nothing: an upstream that
/// stopped answering.
pub(crate) struct Silent {
    port: u16,
    release: Arc<AtomicBool>,
    holder: Option<std::thread::JoinHandle<()>>,
}

impl Silent {
    pub(crate) fn listen() -> Silent {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let released = Arc::clone(&release);
        let holder = std::thread::spawn(move || {
            let mut held = Vec::new();
            while !released.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => held.push(stream),
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Silent { port, release, holder: Some(holder) }
    }

    pub(crate) fn upstream(&self) -> String {
        self.upstream_over("git")
    }

    /// The upstream as a URL of another transport: `http` makes git
    /// start its remote helper.
    pub(crate) fn upstream_over(&self, scheme: &str) -> String {
        format!("{scheme}://127.0.0.1:{}/upstream.git", self.port)
    }

    /// The address of the listener, as it stands in the command line of
    /// every process that fetches from it.
    pub(crate) fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
}

impl Drop for Silent {
    fn drop(&mut self) {
        self.release.store(true, Ordering::Release);
        if let Some(holder) = self.holder.take() {
            let _ = holder.join();
        }
    }
}

/// A fetch from an upstream that accepts the connection and then says
/// nothing is stopped at the fetch limit: the pass ends, the failure is
/// in the event log, and the loop goes on with what the mirror holds.
#[test]
fn a_fetch_from_an_upstream_that_says_nothing_is_stopped_at_its_limit() {
    let rig = Rig::new(84, 12, 2);
    let up = &rig.upstream;
    // A server with a mirror and main ingested.
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let main = up.rev("main");
    running.stop();

    let silent = Silent::listen();
    let mut options = rig.options(&["refs/heads/main"]);
    options.upstream = silent.upstream();
    options.limits.fetch = Duration::from_secs(2);
    let running = rig.start_with(options);
    let started = Instant::now();
    let error = running.server().upkeep().poll_once().unwrap_err();
    let took = started.elapsed();
    assert!(matches!(error, ServerError::GitLate { .. }), "{error}");
    assert!(took >= Duration::from_secs(2) && took < Duration::from_secs(60), "{took:?}");
    let fetch = rig.events_of(op::MIRROR_UPKEEP).pop().unwrap();
    assert_eq!(fetch.error.as_ref().map(|error| error.code.as_str()), Some("server.git_late"));
    // What the mirror holds is still synced, resolved and leased.
    assert_eq!(running.server().upkeep().sync().unwrap(), 0);
    let item = running.resolve(&["refs/heads/main"], &[], true).items.remove(0);
    assert_eq!(item.state, IngestState::Ingested as i32);
    let lease = running.try_lease("node-a", &[main], 60).unwrap();
    assert_eq!(lease.grants[0].state, LeaseState::Granted as i32);
    // A call that needs the fetch ends with the fetch, as a failure:
    // whether upstream has the name is not known.
    let started = Instant::now();
    let status = running
        .resolve_within(&["refs/heads/absent"], &[], true, Duration::from_secs(40))
        .unwrap_err();
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
    assert!(status.message().contains("no end within 2 s"), "{}", status.message());
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
}

/// While a fetch hangs, a call that needs it answers inside its own
/// deadline and holds no thread meanwhile; and a server that stops does
/// not wait for the fetch: the git process is stopped.
#[test]
fn a_call_and_a_stop_do_not_wait_for_a_fetch_that_hangs() {
    let rig = Rig::new(88, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    running.stop();

    let silent = Silent::listen();
    let mut options = rig.options(&["refs/heads/main"]);
    options.upstream = silent.upstream();
    // The fetch limit is far away: nothing here waits for it.
    options.limits.fetch = Duration::from_secs(600);
    // Two places. One is held by the one fetch-through that runs; a
    // call that kept the other while it waits for the fetch would keep
    // every later call out.
    options.limits.unary_places = 2;
    let running = rig.start_with(options);
    // The upkeep loop's pass hangs in its fetch.
    let server = Arc::clone(running.server());
    let pass = std::thread::spawn(move || server.upkeep().poll_once());
    std::thread::sleep(Duration::from_millis(500));

    // Calls that need a fetch-through wait behind it. Each answers at
    // nine tenths of its deadline, with a status and not with UNKNOWN.
    let asked = Instant::now();
    let waiting: Vec<_> = (0..8)
        .map(|_| {
            let mut client = running.client();
            let mut request = versioned(ResolveRefRequest {
                repository: REPOSITORY.into(),
                refs: vec!["refs/heads/absent".into()],
                ingest: true,
                ..Default::default()
            });
            request.set_timeout(Duration::from_secs(10));
            running.runtime().spawn(async move { client.resolve_ref(request).await.map(|_| ()) })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    // Beside them, what the mirror holds is resolved at once.
    let known = Instant::now();
    let item = running.resolve(&["refs/heads/main"], &[], true).items.remove(0);
    assert_eq!(item.state, IngestState::Ingested as i32);
    assert!(known.elapsed() < Duration::from_secs(5), "{:?}", known.elapsed());
    for call in waiting {
        let status = running.runtime().block_on(call).unwrap().unwrap_err();
        assert_eq!(status.code(), Code::Unavailable, "{status:?}");
        assert!(status.message().contains("the call's deadline"), "{}", status.message());
    }
    let waited = asked.elapsed();
    assert!(waited >= Duration::from_secs(8) && waited < Duration::from_secs(10), "{waited:?}");

    // The server stops: the pass ends now, with the server's word.
    let stopping = Instant::now();
    running.server().stop();
    let ended = pass.join().unwrap();
    assert!(matches!(ended, Err(ServerError::Stopping)), "{ended:?}");
    assert!(stopping.elapsed() < Duration::from_secs(20), "{:?}", stopping.elapsed());
}

/// The loop makes sure of the commits the ref log names before its
/// first fetch: a commit table that was lost is made good also while
/// upstream does not answer.
#[test]
fn a_lost_commit_table_is_made_good_before_the_first_fetch() {
    let rig = Rig::new(89, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    assert_eq!(running.poll(), 1);
    running.stop();
    let table = rig.state_dir().join("commits");
    std::fs::OpenOptions::new().write(true).open(&table).unwrap().set_len(32).unwrap();

    let silent = Silent::listen();
    let mut options = rig.options(&["refs/heads/main"]);
    options.upstream = silent.upstream();
    options.limits.fetch = Duration::from_secs(600);
    let running = rig.start_with(options);
    let state = || running.resolve(&["refs/heads/main"], &[], false).items.remove(0).state;
    assert_eq!(state(), IngestState::Pending as i32);
    // The loop, as the binary runs it. Its first fetch never answers.
    let server = Arc::clone(running.server());
    let upkeep = std::thread::spawn(move || server.run_upkeep(Duration::from_secs(3600)));
    let deadline = Instant::now() + Duration::from_secs(60);
    while state() != IngestState::Ingested as i32 {
        assert!(Instant::now() < deadline, "the commit the log names stayed pending");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The loop is in its fetch; a server that stops ends it.
    let stopping = Instant::now();
    running.server().stop();
    upkeep.join().unwrap();
    assert!(stopping.elapsed() < Duration::from_secs(20), "{:?}", stopping.elapsed());
}

/// One `GetBlobs` stream: the node opens it, reads nothing for `pause`,
/// then reads to the end. Returns the chunks read, whether one was
/// marked last, and how the stream ended.
async fn paused_reader(
    mut client: HyperrepoClient<Channel>,
    batch: BlobBatch,
    pause: Duration,
) -> (usize, bool, Result<(), Status>) {
    let mut stream =
        client.get_blobs(versioned(tokio_stream::iter(vec![batch]))).await.unwrap().into_inner();
    tokio::time::sleep(pause).await;
    let (mut chunks, mut last) = (0usize, false);
    loop {
        match tokio::time::timeout(Duration::from_secs(60), stream.message()).await {
            Err(_) => return (chunks, last, Err(Status::deadline_exceeded("no end in 60 s"))),
            Ok(Ok(Some(chunk))) => {
                chunks += 1;
                last |= chunk.last;
            }
            Ok(Ok(None)) => return (chunks, last, Ok(())),
            Ok(Err(status)) => return (chunks, last, Err(status)),
        }
    }
}

/// A stream whose producer gave up on a node that read nothing ends
/// with `UNAVAILABLE` whenever the node reads again, after the messages
/// that were queued. It never ends as a success without its last
/// message: when the producer gives up the stream's queue is full, and
/// the status does not need room in it.
#[test]
fn a_stream_the_server_gave_up_on_ends_with_its_status() {
    let rig = Rig::new(85, 12, 2);
    let up = &rig.upstream;
    up.commit_file("big.bin", &noise(140_000, 0x85), "incompressible");
    let stall = Duration::from_secs(3);
    let mut options = rig.options(&["refs/heads/main"]);
    options.limits.stream_stall = stall;
    let running = rig.start_with(options);
    running.poll();
    let blob: Oid = up.git(&["rev-parse", "main:big.bin"]).parse().unwrap();
    // 200 times the blob: 28 MB of frames, more than a stream's window
    // (4 MiB) and its queue hold.
    let copies = 200usize;
    let batch = BlobBatch {
        repository: REPOSITORY.into(),
        batch_id: 1,
        blob_oids: hr_proto::pack_oids(&vec![blob; copies]).into(),
        ..Default::default()
    };
    // Three nodes, each on a connection of its own: one reads at once,
    // one after two stall bounds, one after more than three.
    let pauses = [Duration::ZERO, stall * 2, stall * 3 + Duration::from_secs(2)];
    let readers: Vec<_> = pauses
        .iter()
        .map(|pause| {
            running.runtime().spawn(paused_reader(running.client(), batch.clone(), *pause))
        })
        .collect();
    let results: Vec<_> =
        readers.into_iter().map(|reader| running.runtime().block_on(reader).unwrap()).collect();
    let (chunks, last, end) = &results[0];
    assert!(*last && end.is_ok(), "a node that reads at once: {chunks} chunks, {end:?}");
    for ((chunks, last, end), pause) in results[1..].iter().zip(&pauses[1..]) {
        assert!(!*last && *chunks < copies, "after {pause:?} the stream was whole");
        let status = end.as_ref().expect_err("a stream the server gave up on ended as a success");
        assert_eq!(status.code(), Code::Unavailable, "after {pause:?}: {status:?}");
        assert!(status.message().contains("read nothing of the stream"), "{}", status.message());
    }
    running.stop();
    let calls: Vec<Option<String>> = rig
        .events_of(op::SERVER_RPC)
        .iter()
        .filter(|event| event.fields["method"] == "GetBlobs")
        .map(|event| event.error.as_ref().map(|error| error.code.clone()))
        .collect();
    let stalled = calls.iter().filter(|code| code.as_deref() == Some("server.stalled")).count();
    assert_eq!((calls.len(), stalled), (3, 2), "{calls:?}");
}

/// Calls that wait for an ingest hold no thread: with four blocking
/// threads in all and forty calls waiting for one ingest, a lease is
/// renewed, a ref resolved and a tree stream served while it runs.
#[test]
fn calls_that_wait_for_an_ingest_hold_no_thread() {
    let rig = Rig::new(86, 12, 2);
    let up = &rig.upstream;
    let mut options = rig.options(&["refs/heads/main"]);
    options.limits.stream_producers = 2;
    options.limits.unary_places = 2;
    let running = rig.start_with(options.clone());
    running.poll();
    let main = up.rev("main");
    let root = up.tree_of(&main);
    running.stop();

    // The same server with a git whose attribute check takes five
    // seconds, and a commit that has a path to ask about.
    options.git = GIT_ATTR_SLOW.into();
    let running = rig.start_with(options);
    up.git(&["checkout", "-q", "-b", "slow", "main"]);
    let slow = up.commit_file("slow/new.txt", b"new\n", "a new path");
    up.git(&["checkout", "-q", "main"]);
    running.server().upkeep().fetch().unwrap();
    let clients: Vec<_> = (0..4).map(|_| running.client()).collect();
    let waiters: Vec<_> = (0..40usize)
        .map(|index| {
            let mut client = clients[index % clients.len()].clone();
            let request = ResolveRefRequest {
                repository: REPOSITORY.into(),
                commits: hr_proto::pack_oids(&[slow]).into(),
                ingest: true,
                ..Default::default()
            };
            running.runtime().spawn(async move {
                client.resolve_ref(versioned(request)).await.map(tonic::Response::into_inner)
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs(1));

    let beside = Instant::now();
    let lease = running.try_lease("node-a", &[main], 60).unwrap();
    assert_eq!(lease.grants[0].state, LeaseState::Granted as i32);
    let item = running.resolve(&["refs/heads/main"], &[], false).items.remove(0);
    assert_eq!(item.state, IngestState::Ingested as i32);
    assert!(!running.trees(&root, &[], Some(&main)).records.is_empty());
    let took = beside.elapsed();
    let still_waiting = waiters.iter().filter(|waiter| !waiter.is_finished()).count();
    assert_eq!(still_waiting, 40, "the ingest ended before the calls beside it were made");
    assert!(took < Duration::from_secs(4), "the calls beside the ingest took {took:?}");

    for waiter in waiters {
        let answer = running.runtime().block_on(waiter).unwrap().unwrap();
        assert_eq!(answer.items[0].state, IngestState::Ingested as i32);
        assert_eq!(oid_of(&answer.items[0].root_tree), up.tree_of(&slow));
    }
    let asked: Vec<_> = rig
        .ingests()
        .iter()
        .filter(|event| event.fields["attribute_paths"] == 1)
        .cloned()
        .collect();
    assert_eq!(asked.len(), 1, "forty calls for one commit are one ingest");
}

/// The first message of a stream, or `None` when there is none within
/// `wait`.
fn first_message<T>(
    running: &crate::support::Running,
    open: impl Future<Output = Result<tonic::Response<tonic::Streaming<T>>, Status>>,
    wait: Duration,
) -> Option<T> {
    running.runtime().block_on(async {
        let mut stream = open.await.unwrap().into_inner();
        match tokio::time::timeout(wait, stream.message()).await {
            Ok(message) => Some(message.unwrap().expect("the stream ended without a message")),
            Err(_) => None,
        }
    })
}

/// Which places each call takes. A server with no place for a stream
/// producer answers `ResolveRef` and `Lease` and produces no stream; a
/// server with no place for a call that answers once produces every
/// stream and answers neither. So a stream never holds a thread of the
/// other kind, whichever of the three it is.
#[test]
fn each_kind_of_call_takes_a_place_of_its_own_kind() {
    let rig = Rig::new(87, 12, 2);
    let up = &rig.upstream;
    let main = up.rev("main");
    let root = up.tree_of(&main);
    let blob = *up.closure(&root).blobs.iter().next().unwrap();
    let serve = |producers: usize, unary: usize| {
        let mut options = rig.options(&["refs/heads/main"]);
        options.limits.stream_producers = producers;
        options.limits.unary_places = unary;
        rig.start_with(options)
    };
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
    let batch = BlobBatch {
        repository: REPOSITORY.into(),
        batch_id: 1,
        blob_oids: hr_proto::pack_oids(&[blob]).into(),
        ..Default::default()
    };
    // Whether each of the three streams starts within `wait`.
    let streams = |running: &crate::support::Running, wait: Duration| -> [bool; 3] {
        let mut client = running.client();
        let tree = first_message(running, client.get_trees(versioned(trees.clone())), wait);
        let mut client = running.client();
        let segment =
            first_message(running, client.get_segments(versioned(segments.clone())), wait);
        let mut client = running.client();
        let batches = tokio_stream::iter(vec![batch.clone()]);
        let blobs = first_message(running, client.get_blobs(versioned(batches)), wait);
        [tree.is_some(), segment.is_some(), blobs.is_some()]
    };
    let half = Duration::from_millis(500);

    // No place for a stream producer.
    let running = serve(0, 2);
    running.poll();
    let item = running.resolve(&["refs/heads/main"], &[], true).items.remove(0);
    assert_eq!(item.state, IngestState::Ingested as i32);
    let lease = running.try_lease("node-a", &[main], 60).unwrap();
    assert_eq!(lease.grants[0].state, LeaseState::Granted as i32);
    assert_eq!(streams(&running, half), [false; 3], "a stream was produced without a place");
    running.stop();

    // No place for a call that answers once.
    let running = serve(2, 0);
    assert_eq!(streams(&running, Duration::from_secs(60)), [true; 3]);
    let resolve = running.resolve_within(&["refs/heads/main"], &[], false, half).unwrap_err();
    assert_eq!(resolve.code(), Code::Cancelled, "ResolveRef was answered: {resolve:?}");
    let mut client = running.client();
    let mut lease = versioned(hr_proto::v1::LeaseRequest {
        repository: REPOSITORY.into(),
        node: "node-a".into(),
        commits: hr_proto::pack_oids(&[main]).into(),
        duration_secs: 60,
    });
    lease.set_timeout(half);
    let lease = running.runtime().block_on(client.lease(lease)).unwrap_err();
    assert_eq!(lease.code(), Code::Cancelled, "Lease was answered: {lease:?}");
}
