//! What the loopback tests share: an upstream repository driven by
//! stock git, a server over it, and a blocking client.

// Each test module uses a part of this one.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hr_api::event::{Event, MemorySink};
use hr_core::{ContentId, Oid};
use hr_proto::v1::hyperrepo_client::HyperrepoClient;
use hr_proto::v1::{
    BlobBatch, BlobChunk, GetSegmentsRequest, GetTreesRequest, LeaseRequest, LeaseResponse,
    RefEvent, ResolveRefRequest, ResolveRefResponse, SegmentMode, SegmentsDone, TreesDone,
    WatchRefsRequest, segment_chunk, tree_chunk,
};
use hr_server::server::{Limits, Server, ServerOptions};
use hr_testkit::{FixtureConfig, FixtureInfo, GitEnv, TempDir, generate_fixture};
use tokio::runtime::Runtime;
use tonic::codegen::tokio_stream;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;
use tonic::{Request, Status, Streaming};

/// The repository name every test server serves.
pub(crate) const REPOSITORY: &str = "fixture";

/// A program that plays stock git and never answers `check-attr`
/// (`ServerOptions::git`).
pub(crate) const GIT_ATTR_NEVER: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-git/attr-never");

/// A program that plays stock git and answers `check-attr` five seconds
/// late.
pub(crate) const GIT_ATTR_SLOW: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-git/attr-slow");

/// A fixture repository that plays upstream, changed with stock git.
pub(crate) struct Upstream {
    pub(crate) dir: PathBuf,
    env: GitEnv,
    step: AtomicU64,
}

impl Upstream {
    /// Run git in the upstream and return its trimmed output.
    pub(crate) fn git(&self, args: &[&str]) -> String {
        String::from_utf8(self.git_bytes(args)).unwrap().trim_end().to_owned()
    }

    pub(crate) fn git_bytes(&self, args: &[&str]) -> Vec<u8> {
        // Every commit gets its own date, so that ids are reproducible.
        let step = self.step.fetch_add(1, Ordering::Relaxed);
        self.env.git_ok(&self.dir, step, args).unwrap().stdout
    }

    pub(crate) fn rev(&self, rev: &str) -> Oid {
        self.git(&["rev-parse", "--verify", &format!("{rev}^{{commit}}")]).parse().unwrap()
    }

    pub(crate) fn tree_of(&self, commit: &Oid) -> Oid {
        self.git(&["rev-parse", "--verify", &format!("{commit}^{{tree}}")]).parse().unwrap()
    }

    /// The first-parent chain that ends at `tip`, oldest first.
    pub(crate) fn first_parents(&self, tip: &str) -> Vec<Oid> {
        let mut chain: Vec<Oid> = self
            .git(&["rev-list", "--first-parent", tip])
            .lines()
            .map(|line| line.parse().unwrap())
            .collect();
        chain.reverse();
        chain
    }

    /// Write a file, commit it on the checked-out branch and return the
    /// commit.
    pub(crate) fn commit_file(&self, path: &str, content: &[u8], message: &str) -> Oid {
        let file = self.dir.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
        self.git(&["add", "-f", "--", path]);
        self.git(&["commit", "-q", "-m", message]);
        self.rev("HEAD")
    }

    /// The trees of a root tree (itself included) and its files with
    /// their blob ids, as stock git lists them. Submodules are left out.
    pub(crate) fn closure(&self, root: &Oid) -> Closure {
        let mut closure = Closure::default();
        closure.trees.insert(*root);
        let listing = self.git_bytes(&["ls-tree", "-r", "-t", "-z", &root.to_string()]);
        for line in listing.split(|byte| *byte == 0).filter(|line| !line.is_empty()) {
            let tab = line.iter().position(|byte| *byte == b'\t').unwrap();
            let mut fields = std::str::from_utf8(&line[..tab]).unwrap().split(' ');
            let (mode, kind, oid) =
                (fields.next().unwrap(), fields.next().unwrap(), fields.next().unwrap());
            let oid: Oid = oid.parse().unwrap();
            match kind {
                "tree" => {
                    closure.trees.insert(oid);
                }
                "blob" => {
                    closure.blobs.insert(oid);
                    closure.files.push((line[tab + 1..].to_vec(), oid));
                    closure.regular += usize::from(mode.starts_with("100"));
                }
                _ => {}
            }
        }
        closure
    }

    /// The content of a blob, from stock git.
    pub(crate) fn blob(&self, oid: &Oid) -> Vec<u8> {
        self.git_bytes(&["cat-file", "blob", &oid.to_string()])
    }

    /// Feed `stream` to stock `git fast-import`: commits whose trees no
    /// working tree on this machine could hold, made by one process.
    pub(crate) fn fast_import(&self, stream: &[u8]) {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("git")
            .current_dir(&self.dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stream).unwrap();
        assert!(child.wait().unwrap().success(), "git fast-import failed");
    }
}

/// What a root tree reaches, by stock git.
#[derive(Default, Clone)]
pub(crate) struct Closure {
    pub(crate) trees: BTreeSet<Oid>,
    pub(crate) blobs: BTreeSet<Oid>,
    /// Paths in `ls-tree` order, with their blobs.
    pub(crate) files: Vec<(Vec<u8>, Oid)>,
    /// How many of the files are regular files, not symlinks.
    pub(crate) regular: usize,
}

/// One entry of a tree to write: mode, name, object.
pub(crate) type RawEntry = (&'static str, Vec<u8>, Oid);

/// Git objects written into an upstream with stock `git hash-object`,
/// without its working tree: trees no checkout on this machine could
/// hold (2,000 levels deep, a path longer than the system allows) and
/// two root trees that differ in one chosen entry.
pub(crate) struct Objects<'a> {
    up: &'a Upstream,
    /// Where an object's body is written before git hashes it.
    dir: PathBuf,
    next: AtomicU64,
}

impl<'a> Objects<'a> {
    pub(crate) fn new(rig: &'a Rig) -> Objects<'a> {
        let dir = rig.scratch().join("objects");
        std::fs::create_dir_all(&dir).unwrap();
        Objects { up: &rig.upstream, dir, next: AtomicU64::new(0) }
    }

    fn hash(&self, kind: &str, body: &[u8]) -> Oid {
        let file = self.dir.join(format!("object-{}", self.next.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&file, body).unwrap();
        let path = file.to_str().unwrap();
        let oid = self
            .up
            .git(&["hash-object", "--literally", "-t", kind, "-w", "--no-filters", path])
            .parse()
            .unwrap();
        std::fs::remove_file(file).unwrap();
        oid
    }

    pub(crate) fn blob(&self, content: &[u8]) -> Oid {
        self.hash("blob", content)
    }

    /// A tree with these entries, sorted here in git's tree order.
    pub(crate) fn tree(&self, entries: &[RawEntry]) -> Oid {
        let key = |entry: &RawEntry| {
            let mut key = entry.1.clone();
            if entry.0 == "40000" {
                key.push(b'/');
            }
            key
        };
        let mut sorted: Vec<&RawEntry> = entries.iter().collect();
        sorted.sort_by_key(|entry| key(entry));
        let mut raw = Vec::new();
        for (mode, name, oid) in sorted {
            raw.extend_from_slice(mode.as_bytes());
            raw.push(b' ');
            raw.extend_from_slice(name);
            raw.push(0);
            raw.extend_from_slice(oid.as_bytes());
        }
        self.hash("tree", &raw)
    }

    pub(crate) fn commit(&self, tree: &Oid, parents: &[Oid], message: &str) -> Oid {
        let mut args =
            vec!["commit-tree".to_owned(), tree.to_string(), "-m".into(), message.into()];
        for parent in parents {
            args.push("-p".into());
            args.push(parent.to_string());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.up.git(&args).parse().unwrap()
    }

    pub(crate) fn set_ref(&self, name: &str, commit: &Oid) {
        self.up.git(&["update-ref", name, &commit.to_string()]);
    }
}

/// One test's world: scratch space, an upstream and the event sink of
/// its servers.
pub(crate) struct Rig {
    scratch: TempDir,
    pub(crate) upstream: Upstream,
    pub(crate) info: FixtureInfo,
    pub(crate) events: Arc<MemorySink>,
}

impl Rig {
    /// A rig over a fixture of `files` files and `commits` commits on
    /// `main`.
    pub(crate) fn new(seed: u64, files: usize, commits: usize) -> Rig {
        let scratch = TempDir::new("hr-server-loopback").unwrap();
        let dir = scratch.path().join("upstream");
        let info = generate_fixture(&dir, &FixtureConfig { seed, files, commits }).unwrap();
        let env = GitEnv::prepare(&scratch.path().join("gitenv"), scratch.path()).unwrap();
        // Dates after the fixture's own.
        let upstream = Upstream { dir, env, step: AtomicU64::new(100_000) };
        Rig { scratch, upstream, info, events: Arc::new(MemorySink::default()) }
    }

    pub(crate) fn state_dir(&self) -> PathBuf {
        self.scratch.path().join("state")
    }

    pub(crate) fn options(&self, watched: &[&str]) -> ServerOptions {
        ServerOptions {
            repository: REPOSITORY.into(),
            state_dir: self.state_dir(),
            upstream: self.upstream.dir.to_string_lossy().into_owned(),
            watched_refs: watched.iter().map(|pattern| (*pattern).to_owned()).collect(),
            resolve_lfs: false,
            git: "git".into(),
            heartbeat: Duration::from_millis(50),
            limits: Limits::default(),
        }
    }

    /// Open a server over the rig's state and serve it on a free
    /// loopback port. Upkeep does not run by itself: a test calls
    /// [`Running::poll`], so that nothing depends on timing.
    pub(crate) fn start(&self, watched: &[&str]) -> Running {
        self.start_with(self.options(watched))
    }

    pub(crate) fn start_with(&self, options: ServerOptions) -> Running {
        // The runtime the binary builds for these limits, with fewer
        // worker threads: a test's server has few nodes.
        let runtime =
            hr_server::server::runtime(&options.limits).worker_threads(2).build().unwrap();
        let server = Arc::new(Server::open(options, self.events.clone()).unwrap());
        let listener = runtime.block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let serving = {
            let server = Arc::clone(&server);
            runtime.spawn(async move {
                server
                    .serve(listener, async {
                        // A dropped sender stops the server too.
                        let _ = stopped.await;
                    })
                    .await
                    .unwrap();
            })
        };
        Running {
            server: Some(server),
            runtime: Some(runtime),
            addr,
            stop: Some(stop),
            serving: Some(serving),
        }
    }

    pub(crate) fn scratch(&self) -> &Path {
        self.scratch.path()
    }

    /// Wait until the ingest worker is idle and has maintained the
    /// store: until the last thing it reported is a maintenance pass.
    /// After that the store's segments stay as they are until the next
    /// ingest.
    pub(crate) fn settle(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            let last = self.events_of(hr_api::event::op::SERVER_INGEST).pop();
            if last.is_none_or(|event| event.fields.contains_key("maintenance")) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "the store was not maintained");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The ingest events of commits, without the maintenance passes.
    pub(crate) fn ingests(&self) -> Vec<Event> {
        let mut events = self.events_of(hr_api::event::op::SERVER_INGEST);
        events.retain(|event| event.commit.is_some());
        events
    }

    /// The events of every server of this rig with the given operation.
    pub(crate) fn events_of(&self, op: &str) -> Vec<Event> {
        self.events.events().into_iter().filter(|event| event.op == op).collect()
    }

    /// A git environment for running stock git on the server's mirror.
    pub(crate) fn mirror_git(&self, args: &[&str]) -> String {
        let mirror = self.state_dir().join("mirror.git");
        let mut full = vec!["--git-dir", mirror.to_str().unwrap()];
        full.extend(args);
        self.upstream.git(&full)
    }
}

/// A request with the version metadata every call must carry.
pub(crate) fn versioned<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    let metadata = request.metadata_mut();
    metadata
        .insert(hr_proto::META_PROTOCOL_VERSION, MetadataValue::from(hr_proto::PROTOCOL_VERSION));
    metadata
        .insert(hr_proto::META_ACCEPT_STORE_FORMAT, MetadataValue::from(hr_store::FORMAT_VERSION));
    request
}

/// What a `GetTrees` stream delivered.
#[derive(Default)]
pub(crate) struct TreesAnswer {
    /// The tree records, verbatim, in arrival order.
    pub(crate) records: Vec<Vec<u8>>,
    /// The aux frame stream.
    pub(crate) aux: Vec<u8>,
    /// Messages on the stream.
    pub(crate) messages: usize,
    pub(crate) done: Option<TreesDone>,
}

impl TreesAnswer {
    /// The tree of every record, each checked against its git hash.
    pub(crate) fn trees(&self) -> Vec<Oid> {
        self.records
            .iter()
            .map(|record| {
                let view = hr_store::TreeView::parse(record).unwrap();
                view.verify_git_hash().unwrap();
                view.oid()
            })
            .collect()
    }
}

/// What a `GetSegments` stream delivered.
#[derive(Default)]
pub(crate) struct SegmentsAnswer {
    pub(crate) stream_id: Vec<u8>,
    /// The frame stream, from the request's offset.
    pub(crate) bytes: Vec<u8>,
    pub(crate) done: Option<SegmentsDone>,
}

/// Split a frame stream into its blobs, each verified against its id.
pub(crate) fn decode_frames(mut stream: &[u8]) -> Vec<(ContentId, Vec<u8>)> {
    let mut blobs = Vec::new();
    while !stream.is_empty() {
        let (frame, rest) = hr_store::Frame::split_first(stream).unwrap();
        frame.verify_content().unwrap();
        let mut content = Vec::new();
        frame.decode_into(&mut content).unwrap();
        blobs.push((frame.id(), content));
        stream = rest;
    }
    blobs
}

/// A server that is serving, and a blocking client for it.
pub(crate) struct Running {
    server: Option<Arc<Server>>,
    runtime: Option<Runtime>,
    pub(crate) addr: SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    serving: Option<tokio::task::JoinHandle<()>>,
}

impl Running {
    pub(crate) fn server(&self) -> &Arc<Server> {
        self.server.as_ref().unwrap()
    }

    pub(crate) fn runtime(&self) -> &Runtime {
        self.runtime.as_ref().unwrap()
    }

    /// One upkeep pass: fetch, ingest the watched refs, publish.
    pub(crate) fn poll(&self) -> usize {
        self.server().upkeep().poll_once().unwrap()
    }

    pub(crate) fn client(&self) -> HyperrepoClient<Channel> {
        let endpoint = tonic::transport::Endpoint::from_shared(format!("http://{}", self.addr))
            .unwrap()
            .tcp_nodelay(true)
            .initial_stream_window_size(hr_proto::H2_STREAM_WINDOW)
            .initial_connection_window_size(hr_proto::H2_CONNECTION_WINDOW);
        let channel = self.runtime().block_on(endpoint.connect()).unwrap();
        HyperrepoClient::new(channel).max_decoding_message_size(hr_proto::MAX_MESSAGE_BYTES)
    }

    pub(crate) fn try_resolve(
        &self,
        refs: &[&str],
        commits: &[Oid],
        ingest: bool,
    ) -> Result<ResolveRefResponse, Status> {
        let request = ResolveRefRequest {
            repository: REPOSITORY.into(),
            refs: refs.iter().map(|name| (*name).to_owned()).collect(),
            commits: hr_proto::pack_oids(commits).into(),
            ingest,
        };
        let mut client = self.client();
        self.runtime()
            .block_on(client.resolve_ref(versioned(request)))
            .map(tonic::Response::into_inner)
    }

    pub(crate) fn resolve(
        &self,
        refs: &[&str],
        commits: &[Oid],
        ingest: bool,
    ) -> ResolveRefResponse {
        self.try_resolve(refs, commits, ingest).unwrap()
    }

    /// `ResolveRef` with a deadline the node states (`grpc-timeout`).
    pub(crate) fn resolve_within(
        &self,
        refs: &[&str],
        commits: &[Oid],
        ingest: bool,
        within: Duration,
    ) -> Result<ResolveRefResponse, Status> {
        let mut request = versioned(ResolveRefRequest {
            repository: REPOSITORY.into(),
            refs: refs.iter().map(|name| (*name).to_owned()).collect(),
            commits: hr_proto::pack_oids(commits).into(),
            ingest,
        });
        request.set_timeout(within);
        let mut client = self.client();
        self.runtime().block_on(client.resolve_ref(request)).map(tonic::Response::into_inner)
    }

    pub(crate) fn try_trees(
        &self,
        root: &Oid,
        haves: &[Oid],
        commit: Option<&Oid>,
    ) -> Result<TreesAnswer, Status> {
        let request = GetTreesRequest {
            repository: REPOSITORY.into(),
            root_tree: hr_proto::pack_oids(&[*root]).into(),
            have_roots: hr_proto::pack_oids(haves).into(),
            commit: commit.map(|commit| hr_proto::pack_oids(&[*commit])).unwrap_or_default().into(),
        };
        let mut client = self.client();
        self.runtime().block_on(async {
            let mut stream = client.get_trees(versioned(request)).await?.into_inner();
            let mut answer = TreesAnswer::default();
            while let Some(chunk) = stream.message().await? {
                answer.messages += 1;
                // Nothing follows the last message.
                assert!(answer.done.is_none());
                match chunk.part.unwrap() {
                    tree_chunk::Part::Trees(trees) => {
                        // Records come before the aux frames.
                        assert!(answer.aux.is_empty());
                        answer.records.extend(trees.records.iter().map(|record| record.to_vec()));
                    }
                    tree_chunk::Part::AuxFrames(frames) => answer.aux.extend_from_slice(&frames),
                    tree_chunk::Part::Done(done) => answer.done = Some(done),
                }
            }
            Ok(answer)
        })
    }

    pub(crate) fn trees(&self, root: &Oid, haves: &[Oid], commit: Option<&Oid>) -> TreesAnswer {
        let answer = self.try_trees(root, haves, commit).unwrap();
        let done = answer.done.as_ref().expect("the stream ended without TreesDone");
        assert_eq!(done.records, answer.records.len() as u64);
        answer
    }

    /// Send `batches` on one `GetBlobs` stream and collect every chunk.
    pub(crate) fn try_blobs(&self, batches: Vec<BlobBatch>) -> Result<Vec<BlobChunk>, Status> {
        let mut client = self.client();
        self.runtime().block_on(async {
            let mut stream =
                client.get_blobs(versioned(tokio_stream::iter(batches))).await?.into_inner();
            let mut chunks = Vec::new();
            while let Some(chunk) = stream.message().await? {
                chunks.push(chunk);
            }
            Ok(chunks)
        })
    }

    pub(crate) fn try_segments(
        &self,
        root: &Oid,
        haves: &[Oid],
        mode: SegmentMode,
        offset: u64,
        stream_id: &[u8],
    ) -> Result<SegmentsAnswer, Status> {
        let request = GetSegmentsRequest {
            repository: REPOSITORY.into(),
            root_tree: hr_proto::pack_oids(&[*root]).into(),
            have_roots: hr_proto::pack_oids(haves).into(),
            mode: mode as i32,
            offset,
            stream_id: stream_id.to_vec().into(),
        };
        let mut client = self.client();
        self.runtime().block_on(async {
            let mut stream = client.get_segments(versioned(request)).await?.into_inner();
            let mut answer = SegmentsAnswer::default();
            let mut first = true;
            while let Some(chunk) = stream.message().await? {
                assert!(answer.done.is_none());
                match chunk.part.unwrap() {
                    segment_chunk::Part::Begin(begin) => {
                        assert!(first, "SegmentsBegin is the first message");
                        answer.stream_id = begin.stream_id.to_vec();
                    }
                    segment_chunk::Part::Frames(frames) => {
                        assert!(!first);
                        answer.bytes.extend_from_slice(&frames);
                    }
                    segment_chunk::Part::Done(done) => answer.done = Some(done),
                }
                first = false;
            }
            Ok(answer)
        })
    }

    pub(crate) fn segments(&self, root: &Oid, haves: &[Oid], mode: SegmentMode) -> SegmentsAnswer {
        let answer = self.try_segments(root, haves, mode, 0, &[]).unwrap();
        assert!(answer.done.is_some(), "the stream ended without SegmentsDone");
        answer
    }

    pub(crate) fn try_lease(
        &self,
        node: &str,
        commits: &[Oid],
        secs: u64,
    ) -> Result<LeaseResponse, Status> {
        let request = LeaseRequest {
            repository: REPOSITORY.into(),
            node: node.into(),
            commits: hr_proto::pack_oids(commits).into(),
            duration_secs: secs,
        };
        let mut client = self.client();
        self.runtime().block_on(client.lease(versioned(request))).map(tonic::Response::into_inner)
    }

    /// Open a `WatchRefs` stream.
    pub(crate) fn watch(&self, patterns: &[&str], cursor: u64) -> Streaming<RefEvent> {
        let patterns = patterns.iter().map(|pattern| (*pattern).to_owned()).collect();
        self.try_watch(patterns, cursor).unwrap()
    }

    pub(crate) fn try_watch(
        &self,
        patterns: Vec<String>,
        cursor: u64,
    ) -> Result<Streaming<RefEvent>, Status> {
        let request = WatchRefsRequest { repository: REPOSITORY.into(), patterns, cursor };
        let mut client = self.client();
        self.runtime()
            .block_on(client.watch_refs(versioned(request)))
            .map(tonic::Response::into_inner)
    }

    /// The next event of a watch that is not a heartbeat.
    pub(crate) fn next_event(&self, stream: &mut Streaming<RefEvent>) -> RefEvent {
        self.runtime().block_on(async {
            loop {
                let event = tokio::time::timeout(Duration::from_secs(60), stream.message())
                    .await
                    .expect("no event within a minute")
                    .unwrap()
                    .expect("the watch ended");
                if !event.r#ref.is_empty() || event.reset {
                    return event;
                }
            }
        })
    }

    /// The next message of a watch, heartbeats included.
    pub(crate) fn next_message(&self, stream: &mut Streaming<RefEvent>) -> RefEvent {
        self.runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(60), stream.message())
                .await
                .expect("no message within a minute")
                .unwrap()
                .expect("the watch ended")
        })
    }

    /// Stop serving and close the server, so that its state can be
    /// opened again.
    pub(crate) fn stop(mut self) {
        self.shut_down();
    }

    /// Stop the server as the binary does on a signal: it takes no new
    /// call, ends its watches and waits for the calls in flight. The
    /// runtime stays, so that a test can read the end of its streams.
    pub(crate) fn stop_serving(&mut self) {
        drop(self.stop.take());
        if let Some(serving) = self.serving.take() {
            // A stream this test still holds must not keep the server.
            self.runtime()
                .block_on(async { tokio::time::timeout(Duration::from_secs(60), serving).await })
                .expect("the server did not stop within a minute")
                .unwrap();
        }
    }

    fn shut_down(&mut self) {
        self.stop_serving();
        // As the binary does: upkeep ends and no git process is waited
        // for any more, so that the runtime's blocking threads end.
        if let Some(server) = &self.server {
            server.stop();
        }
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_secs(10));
        }
        if let Some(server) = self.server.take() {
            // The last handle: the store lock is released here.
            assert_eq!(Arc::strong_count(&server), 1, "a server task outlived its runtime");
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.shut_down();
        }
    }
}

/// The id in a 20-byte field.
pub(crate) fn oid_of(bytes: &[u8]) -> Oid {
    Oid::from_slice(bytes).unwrap()
}
