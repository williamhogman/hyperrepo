//! Test support of hr-fetch.
//!
//! It lives here, not in `hr-testkit`: it needs `FakeUpstream` of this
//! crate, and a shared test crate that depended on `hr-fetch` would give
//! every crate's tests gix, tonic and tokio.
//!
//! - [`FixtureServer`]: a fixture repository made by stock git, ingested
//!   with `hr-ingest` and served by a `FakeUpstream`. The request-count
//!   budgets of this crate (B-MISS-REQUESTS, B-COLD-FETCH-REQUESTS,
//!   B-CREATE-NET-RPCS on the fixture) are integration tests over it.
//! - [`SynthServer`]: a server whose trees a test writes down as data,
//!   with no git involved: for the rules of the fetcher, where a test
//!   needs a tree of an exact shape.
//! - [`Node`]: the node under test: empty stores, a roots file, counters,
//!   an event log and a fetcher.
//! - [`Hooked`]: an honest server in which a test replaces single calls,
//!   for a server that lies, stalls or repeats itself at a chosen moment.
//! - [`forged_frame`]: a frame that passes the frame checksum and holds
//!   other content than its id names.

#![allow(dead_code, reason = "each test binary uses a part of this module")]

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use hr_api::config::FetchConfig;
use hr_api::event::{Event, EventSink};
use hr_common::Counters;
use hr_core::{ContentId, EntryKind, Mode, Oid, TreeEntry};
use hr_fetch::fake::Fault;
use hr_fetch::fetcher::{BlobOutcome, BlobWant, FetchError, FetchStores, Fetcher};
use hr_fetch::upstream::{
    BlobsDone, DeltaRequest, Flow, FrameSink, LeaseGrant, RefEvent, RefQuery, Resolution,
    SegmentCursor, SegmentMode, SegmentsDone, TreeSink, TreesDone,
};
use hr_fetch::{FakeUpstream, Roots, Upstream, UpstreamError};
use hr_store::{BlobStore, Frame, RecordBuilder, TreeStore, TreeView, content_id_of};
use hr_testkit::{FixtureConfig, FixtureInfo, TempDir};

/// The bound of every wait in a test: far beyond what a loaded machine
/// needs, so that reaching it means a hang, not a slow run.
pub(crate) const FAR: Duration = Duration::from_secs(60);

/// A deadline no passing test reaches.
pub(crate) fn far() -> Instant {
    Instant::now() + FAR
}

/// The one answer of a want.
pub(crate) type Answer = Result<BlobOutcome, FetchError>;

/// Waits for the answer of a want.
pub(crate) fn answer(answers: &Receiver<Answer>) -> Answer {
    answers.recv_timeout(FAR).expect("the want was not answered")
}

/// Asserts that a want has ended: its completion ran and is gone, so
/// that no second answer can follow.
pub(crate) fn ended(answers: &Receiver<Answer>) {
    match answers.recv_timeout(FAR) {
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
        other => panic!("the want did not end with its one answer: {other:?}"),
    }
}

/// An event log a test can wait on.
#[derive(Debug, Default)]
pub(crate) struct Events {
    events: Mutex<Vec<Event>>,
    added: Condvar,
}

impl Events {
    pub(crate) fn all(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    /// The events of one operation.
    pub(crate) fn of(&self, operation: &str) -> Vec<Event> {
        self.all().into_iter().filter(|event| event.op == operation).collect()
    }

    /// Waits until `count` events of an operation were emitted. An
    /// operation emits its event when it has ended, the store commit
    /// included: this is how a test waits for a batch to be stored.
    pub(crate) fn wait_for(&self, operation: &str, count: usize) {
        let deadline = far();
        let mut events = self.events.lock().unwrap();
        while events.iter().filter(|event| event.op == operation).count() < count {
            let left = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| panic!("{count} {operation} events did not arrive"));
            events = self.added.wait_timeout(events, left).unwrap().0;
        }
    }
}

impl EventSink for Events {
    fn emit(&self, event: &Event) {
        self.events.lock().unwrap().push(event.clone());
        self.added.notify_all();
    }
}

/// The node under test.
pub(crate) struct Node {
    // Fields drop in this order: the fetcher is shut down before the
    // stores close, and the directory goes last.
    pub(crate) fetcher: Arc<Fetcher>,
    pub(crate) trees: Arc<TreeStore>,
    pub(crate) blobs: Arc<BlobStore>,
    pub(crate) roots: Arc<Roots>,
    pub(crate) counters: Arc<Counters>,
    pub(crate) events: Arc<Events>,
    pub(crate) dir: TempDir,
}

impl Node {
    /// A node with empty stores under a new temporary directory.
    pub(crate) fn new(prefix: &str, upstream: Arc<dyn Upstream>, config: FetchConfig) -> Node {
        let dir = TempDir::new(prefix).unwrap();
        let trees = Arc::new(TreeStore::open(&dir.path().join("store/trees")).unwrap());
        let blobs = Arc::new(BlobStore::open(&dir.path().join("store/blobs")).unwrap());
        let roots = Arc::new(Roots::open(&dir.path().join("store/roots")).unwrap());
        let counters = Arc::new(Counters::new());
        let events = Arc::new(Events::default());
        let stores =
            FetchStores { trees: trees.clone(), blobs: blobs.clone(), roots: roots.clone() };
        let fetcher =
            Arc::new(Fetcher::new(upstream, stores, config, counters.clone(), events.clone()));
        Node { fetcher, trees, blobs, roots, counters, events, dir }
    }

    /// Queues a want that no passing test lets run into its deadline.
    pub(crate) fn ask(&self, want: &BlobWant, key: u64) -> Receiver<Answer> {
        self.ask_until(want, key, far())
    }

    /// Queues a want with a deadline.
    pub(crate) fn ask_until(
        &self,
        want: &BlobWant,
        key: u64,
        deadline: Instant,
    ) -> Receiver<Answer> {
        let (answers, receiver) = channel();
        self.fetcher.request_blob(
            want,
            deadline,
            key,
            Box::new(move |answer| {
                let _ = answers.send(answer);
            }),
        );
        receiver
    }

    /// Queues a want and waits for its answer: a READ.
    pub(crate) fn read(&self, want: &BlobWant, key: u64) -> Answer {
        answer(&self.ask(want, key))
    }

    /// The content of a blob the node holds.
    pub(crate) fn content(&self, id: &ContentId) -> Vec<u8> {
        let mut content = Vec::new();
        self.blobs.get(id, &mut content).unwrap();
        content
    }
}

impl Drop for Node {
    /// A transfer that is still in flight when a test ends writes into
    /// the store: the directory is removed only when the fetcher's
    /// workers are idle, so that nothing is left behind
    /// (R-TEST-HERMETIC-AND-CLEAN).
    fn drop(&mut self) {
        self.fetcher.shutdown();
        let deadline = far();
        while self.fetcher.transfers_in_flight() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Every file and symlink below `root` in a tree store, in path order,
/// as the want a READ of it would queue.
pub(crate) fn wants_below(trees: &TreeStore, commit: Oid, root: Oid) -> Vec<BlobWant> {
    fn visit(
        trees: &TreeStore,
        commit: Oid,
        dir_tree: Oid,
        parent_tree: Option<Oid>,
        wants: &mut Vec<BlobWant>,
    ) {
        let snapshot = trees.snapshot();
        let view = snapshot.get(&dir_tree).unwrap();
        for entry in view.iter() {
            let entry = entry.unwrap();
            match (entry.mode().kind(), entry.content_id()) {
                (EntryKind::Tree, _) => {
                    visit(trees, commit, *entry.oid(), Some(dir_tree), wants);
                }
                (_, Some(id)) => wants.push(BlobWant { id, commit, dir_tree, parent_tree }),
                _ => {}
            }
        }
    }
    let mut wants = Vec::new();
    visit(trees, commit, root, None, &mut wants);
    wants
}

/// A file or a directory of a synthetic tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Entry {
    File(Vec<u8>),
    Dir(Vec<(String, Entry)>),
}

/// A file with this content.
pub(crate) fn file(content: &str) -> Entry {
    Entry::File(content.as_bytes().to_vec())
}

/// A directory with these entries, in any order.
pub(crate) fn dir(entries: Vec<(&str, Entry)>) -> Entry {
    Entry::Dir(entries.into_iter().map(|(name, entry)| (name.to_owned(), entry)).collect())
}

/// `count` directories with one file each: a want in one of them that
/// names no parent has no neighbour, so a batch is exactly its wants.
pub(crate) fn flat(count: usize, salt: &str) -> Entry {
    Entry::Dir(
        (0..count)
            .map(|number| {
                let content = format!("{salt} {number}\n");
                (format!("d{number:04}"), dir(vec![("f", file(&content))]))
            })
            .collect(),
    )
}

/// The want of the one file of directory `number` of a [`flat`] tree,
/// with no parent named.
pub(crate) fn lone(built: &Built, commit: Oid, number: usize) -> BlobWant {
    BlobWant { parent_tree: None, ..built.want(commit, &format!("d{number:04}/f")) }
}

/// The id a git blob with this content has.
pub(crate) fn blob_id(content: &[u8]) -> ContentId {
    content_id_of(&ContentId::Blob(Oid::ZERO), content)
}

/// What a synthetic tree became in the stores.
#[derive(Debug, Clone)]
pub(crate) struct Built {
    /// The root tree.
    pub(crate) root: Oid,
    /// The tree of every directory, by path; the root is `""`.
    pub(crate) dirs: BTreeMap<String, Oid>,
    /// The content id and size of every file, by path.
    pub(crate) files: BTreeMap<String, (ContentId, u64)>,
}

impl Built {
    /// The content id of the file at `path`.
    pub(crate) fn id(&self, path: &str) -> ContentId {
        self.files[path].0
    }

    /// The want a READ of the file at `path` queues: its directory and,
    /// below the root, the directory's parent.
    pub(crate) fn want(&self, commit: Oid, path: &str) -> BlobWant {
        let (dir, _) = path.rsplit_once('/').unwrap_or(("", path));
        let parent_tree = (!dir.is_empty()).then(|| {
            let (parent, _) = dir.rsplit_once('/').unwrap_or(("", dir));
            self.dirs[parent]
        });
        BlobWant { id: self.id(path), commit, dir_tree: self.dirs[dir], parent_tree }
    }
}

/// A commit id for tests: no store keys by it and no git object backs
/// it, so any 20 bytes do.
pub(crate) fn commit_id(number: u16) -> Oid {
    let mut bytes = [0xc0; 20];
    bytes[..2].copy_from_slice(&number.to_be_bytes());
    Oid::from_bytes(bytes)
}

/// Writes a synthetic tree into two stores: every blob and every tree
/// record, the records under the oids git would give them.
pub(crate) fn write_tree(trees: &TreeStore, blobs: &BlobStore, tree: &Entry) -> Built {
    fn build(
        path: &str,
        entries: &[(String, Entry)],
        trees: &mut hr_store::TreeBatch<'_>,
        blobs: &mut hr_store::BlobBatch<'_>,
        built: &mut Built,
    ) -> Oid {
        let mut listed = Vec::new();
        for (name, entry) in entries {
            let below = if path.is_empty() { name.clone() } else { format!("{path}/{name}") };
            let listing = match entry {
                Entry::File(content) => {
                    let id = blob_id(content);
                    let ContentId::Blob(oid) = id else { unreachable!() };
                    blobs.add(&id, content).unwrap();
                    built.files.insert(below, (id, content.len() as u64));
                    TreeEntry::new(name.as_bytes(), Mode::Regular, oid, content.len() as u64, None)
                }
                Entry::Dir(children) => {
                    let oid = build(&below, children, trees, blobs, built);
                    TreeEntry::new(name.as_bytes(), Mode::Tree, oid, 0, None)
                }
            };
            listed.push(listing.unwrap());
        }
        listed.sort_by(|a, b| a.as_ref().cmp_tree_order(&b.as_ref()));
        // The record is encoded twice: once to learn the oid git gives
        // these entries, once under that oid.
        let mut builder = RecordBuilder::new();
        for entry in &listed {
            builder.push(&entry.as_ref()).unwrap();
        }
        let draft = builder.finish(&Oid::ZERO).unwrap();
        let oid = TreeView::parse(draft).unwrap().git_tree_oid().unwrap();
        for entry in &listed {
            builder.push(&entry.as_ref()).unwrap();
        }
        trees.add(builder.finish(&oid).unwrap()).unwrap();
        built.dirs.insert(path.to_owned(), oid);
        oid
    }
    let Entry::Dir(entries) = tree else { panic!("the root of a tree is a directory") };
    let mut built = Built { root: Oid::ZERO, dirs: BTreeMap::new(), files: BTreeMap::new() };
    let mut tree_batch = trees.batch().unwrap();
    let mut blob_batch = blobs.batch().unwrap();
    built.root = build("", entries, &mut tree_batch, &mut blob_batch, &mut built);
    blob_batch.commit().unwrap();
    tree_batch.commit().unwrap();
    built
}

/// A server over stores a test fills from data.
pub(crate) struct SynthServer {
    pub(crate) dir: TempDir,
    pub(crate) trees: Arc<TreeStore>,
    pub(crate) blobs: Arc<BlobStore>,
    pub(crate) upstream: Arc<FakeUpstream>,
}

impl SynthServer {
    pub(crate) fn new(prefix: &str) -> SynthServer {
        let dir = TempDir::new(prefix).unwrap();
        let trees = Arc::new(TreeStore::open(&dir.path().join("trees")).unwrap());
        let blobs = Arc::new(BlobStore::open(&dir.path().join("blobs")).unwrap());
        let upstream = Arc::new(FakeUpstream::new(trees.clone(), blobs.clone()));
        SynthServer { dir, trees, blobs, upstream }
    }

    /// Makes commit `number` hold `tree` on the server.
    pub(crate) fn commit(&self, number: u16, tree: &Entry) -> (Oid, Built) {
        let built = write_tree(&self.trees, &self.blobs, tree);
        let commit = commit_id(number);
        self.upstream.set_commit(commit, built.root);
        (commit, built)
    }

    /// The upstream as a fetcher takes it.
    pub(crate) fn upstream(&self) -> Arc<dyn Upstream> {
        self.upstream.clone()
    }
}

/// Injects a set of faults before each `GetSegments` call, in order.
pub(crate) struct Scripted {
    inner: Arc<FakeUpstream>,
    steps: Mutex<VecDeque<Vec<Fault>>>,
}

impl Scripted {
    pub(crate) fn new(inner: &Arc<FakeUpstream>, steps: Vec<Vec<Fault>>) -> Arc<Scripted> {
        Arc::new(Scripted { inner: inner.clone(), steps: Mutex::new(steps.into()) })
    }
}

impl Upstream for Scripted {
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
        self.inner.get_trees(request, sink)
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
        self.inner.clear_faults();
        for fault in self.steps.lock().unwrap().pop_front().unwrap_or_default() {
            self.inner.inject(fault);
        }
        self.inner.get_segments(request, mode, cursor, sink)
    }

    fn lease(&self, commits: &[Oid], duration: Duration) -> Result<Vec<LeaseGrant>, UpstreamError> {
        self.inner.lease(commits, duration)
    }
}

/// Why a fixture could not be set up. Tests unwrap it.
#[derive(Debug)]
pub(crate) enum SupportError {
    /// A fixture, a store or a helper command failed.
    Setup(String),
}

/// A fixture repository, ingested and served.
///
/// Everything lives below one temporary directory, removed on drop:
/// `repo/` (a repository made by the fixture generator with a fixed
/// seed, identity and dates) and `server/` (an `hr_ingest::IngestStore`
/// filled by `hr_ingest::Ingester`, as hyperrepo-server fills its own,
/// with the pointer policy). The node under test is a [`Node`] of its
/// own.
pub(crate) struct FixtureServer {
    /// The temporary directory.
    pub(crate) dir: TempDir,
    /// What the generator made: head, branches, tags.
    pub(crate) info: FixtureInfo,
    /// The tip of `main`.
    pub(crate) head: Oid,
    /// The root tree of `head`.
    pub(crate) head_tree: Oid,
    /// The first-parent chain of `main`, oldest first, each with its
    /// root tree. The last is `head`.
    pub(crate) history: Vec<(Oid, Oid)>,
    /// The server: the ingested stores opened read-only, with
    /// `refs/heads/main` set and every commit of `history` resolvable.
    pub(crate) upstream: Arc<FakeUpstream>,
}

impl FixtureServer {
    /// Generate, ingest and serve a fixture. `prefix` names the
    /// temporary directory; `config.seed` makes it repeatable.
    pub(crate) fn start(
        prefix: &str,
        config: &FixtureConfig,
    ) -> Result<FixtureServer, SupportError> {
        let setup = |error: &dyn std::fmt::Display| SupportError::Setup(error.to_string());
        let dir = TempDir::new(prefix).map_err(|error| setup(&error))?;
        let repo_dir = dir.path().join("repo");
        let info = hr_testkit::generate_fixture(&repo_dir, config).map_err(|e| setup(&e))?;
        let head: Oid = info.head.parse().map_err(|error| setup(&error))?;
        let server_dir = dir.path().join("server");
        let history = {
            let repo = hr_ingest::SourceRepo::open(&repo_dir).map_err(|error| setup(&error))?;
            let store = hr_ingest::IngestStore::open(&server_dir, hr_ingest::LfsPolicy::Pointer)
                .map_err(|error| setup(&error))?;
            let mut ingester =
                hr_ingest::Ingester::new(&repo, &store, hr_ingest::IngestOptions::default());
            ingester.ingest_range(None, &head).map_err(|error| setup(&error))?;
            store.maintain().map_err(|error| setup(&error))?;
            repo.first_parent_range(None, &head)
                .map_err(|error| setup(&error))?
                .into_iter()
                .map(|info| (info.commit, info.tree))
                .collect::<Vec<_>>()
            // The ingest store, and with it the writer lock, ends here.
        };
        let (_, head_tree) = *history.last().ok_or_else(|| setup(&"the fixture has no commit"))?;
        let trees = TreeStore::open_read_only(&server_dir.join("trees")).map_err(|e| setup(&e))?;
        let blobs = BlobStore::open_read_only(&server_dir.join("blobs")).map_err(|e| setup(&e))?;
        let upstream = Arc::new(FakeUpstream::new(Arc::new(trees), Arc::new(blobs)));
        for (commit, root_tree) in &history {
            upstream.set_commit(*commit, *root_tree);
        }
        upstream.set_ref("refs/heads/main", head, head_tree);
        Ok(FixtureServer { dir, info, head, head_tree, history, upstream })
    }

    /// The fixture repository.
    pub(crate) fn repo(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    /// The upstream as a fetcher takes it.
    pub(crate) fn upstream(&self) -> Arc<dyn Upstream> {
        self.upstream.clone()
    }
}

/// A flag a thread can wait for. A wait gives up after [`FAR`].
#[derive(Default)]
pub(crate) struct Signal {
    set: Mutex<bool>,
    changed: Condvar,
}

impl Signal {
    pub(crate) fn new() -> Arc<Signal> {
        Arc::new(Signal::default())
    }

    pub(crate) fn set(&self) {
        *self.set.lock().unwrap() = true;
        self.changed.notify_all();
    }

    /// Waits for the flag; panics when it is not set within [`FAR`].
    pub(crate) fn wait(&self) {
        let deadline = far();
        let mut set = self.set.lock().unwrap();
        while !*set {
            let left = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| panic!("the signal was not set"));
            set = self.changed.wait_timeout(set, left).unwrap().0;
        }
    }
}

type ResolveHook =
    dyn Fn(&FakeUpstream, &RefQuery) -> Result<Resolution, UpstreamError> + Send + Sync;
type TreesHook = dyn Fn(&FakeUpstream, &DeltaRequest, &mut dyn TreeSink) -> Result<TreesDone, UpstreamError>
    + Send
    + Sync;
type BlobsHook = dyn Fn(&FakeUpstream, &[ContentId], &mut dyn FrameSink) -> Result<BlobsDone, UpstreamError>
    + Send
    + Sync;
type SegmentsHook = dyn Fn(
        &FakeUpstream,
        &DeltaRequest,
        SegmentMode,
        &mut SegmentCursor,
        &mut dyn FrameSink,
    ) -> Result<SegmentsDone, UpstreamError>
    + Send
    + Sync;

/// An honest server in which a test replaces single calls. A hook gets
/// the honest server, so that it can pass the call on, before or after
/// what it adds.
pub(crate) struct Hooked {
    inner: Arc<FakeUpstream>,
    resolve: RwLock<Option<Arc<ResolveHook>>>,
    trees: RwLock<Option<Arc<TreesHook>>>,
    blobs: RwLock<Option<Arc<BlobsHook>>>,
    segments: RwLock<Option<Arc<SegmentsHook>>>,
}

impl Hooked {
    pub(crate) fn new(inner: &Arc<FakeUpstream>) -> Arc<Hooked> {
        Arc::new(Hooked {
            inner: inner.clone(),
            resolve: RwLock::new(None),
            trees: RwLock::new(None),
            blobs: RwLock::new(None),
            segments: RwLock::new(None),
        })
    }

    pub(crate) fn on_resolve(
        &self,
        hook: impl Fn(&FakeUpstream, &RefQuery) -> Result<Resolution, UpstreamError>
        + Send
        + Sync
        + 'static,
    ) {
        *self.resolve.write().unwrap() = Some(Arc::new(hook));
    }

    pub(crate) fn on_trees(
        &self,
        hook: impl Fn(
            &FakeUpstream,
            &DeltaRequest,
            &mut dyn TreeSink,
        ) -> Result<TreesDone, UpstreamError>
        + Send
        + Sync
        + 'static,
    ) {
        *self.trees.write().unwrap() = Some(Arc::new(hook));
    }

    pub(crate) fn on_blobs(
        &self,
        hook: impl Fn(
            &FakeUpstream,
            &[ContentId],
            &mut dyn FrameSink,
        ) -> Result<BlobsDone, UpstreamError>
        + Send
        + Sync
        + 'static,
    ) {
        *self.blobs.write().unwrap() = Some(Arc::new(hook));
    }

    pub(crate) fn on_segments(
        &self,
        hook: impl Fn(
            &FakeUpstream,
            &DeltaRequest,
            SegmentMode,
            &mut SegmentCursor,
            &mut dyn FrameSink,
        ) -> Result<SegmentsDone, UpstreamError>
        + Send
        + Sync
        + 'static,
    ) {
        *self.segments.write().unwrap() = Some(Arc::new(hook));
    }

    /// The server is honest again for every call.
    pub(crate) fn clear(&self) {
        *self.resolve.write().unwrap() = None;
        *self.trees.write().unwrap() = None;
        *self.blobs.write().unwrap() = None;
        *self.segments.write().unwrap() = None;
    }
}

impl Upstream for Hooked {
    fn resolve(&self, query: &RefQuery) -> Result<Resolution, UpstreamError> {
        let hook = self.resolve.read().unwrap().clone();
        match hook {
            Some(hook) => hook(&self.inner, query),
            None => self.inner.resolve(query),
        }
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
        let hook = self.trees.read().unwrap().clone();
        match hook {
            Some(hook) => hook(&self.inner, request, sink),
            None => self.inner.get_trees(request, sink),
        }
    }

    fn get_blobs(
        &self,
        ids: &[ContentId],
        sink: &mut dyn FrameSink,
    ) -> Result<BlobsDone, UpstreamError> {
        let hook = self.blobs.read().unwrap().clone();
        match hook {
            Some(hook) => hook(&self.inner, ids, sink),
            None => self.inner.get_blobs(ids, sink),
        }
    }

    fn get_segments(
        &self,
        request: &DeltaRequest,
        mode: SegmentMode,
        cursor: &mut SegmentCursor,
        sink: &mut dyn FrameSink,
    ) -> Result<SegmentsDone, UpstreamError> {
        let hook = self.segments.read().unwrap().clone();
        match hook {
            Some(hook) => hook(&self.inner, request, mode, cursor, sink),
            None => self.inner.get_segments(request, mode, cursor, sink),
        }
    }

    fn lease(&self, commits: &[Oid], duration: Duration) -> Result<Vec<LeaseGrant>, UpstreamError> {
        self.inner.lease(commits, duration)
    }
}

/// The content whose id [`forged_frame`] names.
pub(crate) const FORGED_NAMES: &str = "review r2 wanted content\n";

/// The content [`forged_frame`] holds.
pub(crate) const FORGED_HOLDS: &str = "review r2 forged content\n";

/// A frame that names the id of [`FORGED_NAMES`], holds the bytes of
/// [`FORGED_HOLDS`] and has a frame checksum that holds: only the
/// content hash tells it from the honest frame, which has the same
/// length. A flipped byte (`Fault::CorruptBlob`) never gets that far:
/// the frame checksum refuses it first.
///
/// The bytes were made with the checksum of hr-store, which this crate
/// does not depend on; what they are is asserted here on every use.
pub(crate) fn forged_frame() -> Vec<u8> {
    const HEX: &str = "4852465200000000ad2ab022ef083d18640803579326e0a25873987800000000000000000000000019000000000000001900000000000000132da2470c5f4eda72657669657720723220666f7267656420636f6e74656e740a";
    let forged: Vec<u8> = (0..HEX.len() / 2)
        .map(|at| u8::from_str_radix(&HEX[2 * at..2 * at + 2], 16).unwrap())
        .collect();
    let frame = Frame::parse(&forged).expect("the forged frame passes the frame checksum");
    assert_eq!(frame.id(), blob_id(FORGED_NAMES.as_bytes()));
    assert!(frame.verify_content().is_err(), "the forged frame holds other content than its id");
    forged
}

/// What a READ makes of an unstored frame, as hr-snapfs does it: parse,
/// compare the id, cut the range. Nothing here hashes.
pub(crate) fn read_as_snapfs(frame: &[u8], id: &ContentId) -> Vec<u8> {
    let parsed = Frame::parse(frame).unwrap();
    assert_eq!(parsed.id(), *id);
    let mut out = vec![0u8; usize::try_from(parsed.real_len()).unwrap()];
    let filled = parsed.read_range(0, &mut out).unwrap();
    out.truncate(filled);
    out
}

/// What a READ is given for an answer: the content, from the frame or
/// from the store.
pub(crate) fn content_read(node: &Node, id: &ContentId, answer: &Answer) -> Vec<u8> {
    match answer {
        Ok(BlobOutcome::Unstored(frame)) => read_as_snapfs(frame, id),
        Ok(BlobOutcome::Stored) => node.content(id),
        Err(error) => panic!("the read failed: {error}"),
    }
}

/// Waits until no transfer runs on the node's workers.
pub(crate) fn wait_idle(node: &Node) {
    let deadline = far();
    while node.fetcher.transfers_in_flight() > 0 {
        assert!(Instant::now() < deadline, "the node's transfers did not end");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A blob store that refuses new files, until this is dropped.
#[cfg(unix)]
pub(crate) struct Refusing {
    dir: PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl Drop for Refusing {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(self.mode));
    }
}

/// Makes the blob store of a node refuse every new file, by making its
/// directory read-only, until the returned guard is dropped. `None`,
/// with a `SKIPPED` line, when this user can write into a read-only
/// directory (root): the store cannot be made to refuse this way.
#[cfg(unix)]
pub(crate) fn refuse_blob_writes(node: &Node) -> Option<Refusing> {
    use std::os::unix::fs::PermissionsExt;
    let dir = node.dir.path().join("store/blobs");
    let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let refusing = Refusing { dir, mode };
    let probe = refusing.dir.join("probe");
    if std::fs::write(&probe, b"").is_ok() {
        std::fs::remove_file(&probe).unwrap();
        println!("SKIPPED: this user can write into a read-only directory");
        return None;
    }
    Some(refusing)
}
