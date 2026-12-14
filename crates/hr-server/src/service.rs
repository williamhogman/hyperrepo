//! The gRPC service.
//!
//! One implementation of the generated `Hyperrepo` trait over the ingest
//! worker, the ref hub, the lease table and the server store, read
//! through hr-store snapshots (`IngestStore::trees().snapshot()`,
//! `IngestStore::blobs().snapshot()`): a call never blocks ingest, and
//! the only call that waits for an ingest is a `ResolveRef` that asked
//! for one, which waits without a thread.
//!
//! Rules of the implementation:
//!
//! - **Versions first.** Every call is checked before anything else
//!   ([`check_versions`]): the request metadata must name this build's
//!   `hr_proto::PROTOCOL_VERSION` and `hr_store::FORMAT_VERSION`. A call
//!   that names another, or none, is refused with `FAILED_PRECONDITION`
//!   and the trailer `hr-refused: version`. No record or frame is sent
//!   under a format the node did not name, whichever call it makes
//!   first.
//! - A tree record goes out as `TreeView::as_bytes`, a blob as
//!   `BlobSnapshot::frame(id)?.as_bytes()`, both without decoding. The
//!   bytes are copied once, from the mapped file into the message: a
//!   `Bytes` that borrows a snapshot needs `unsafe`, which this crate
//!   forbids.
//! - `GetTrees` walks the closure of the root and prunes at every tree
//!   a have root names at the paths the walk opens; the have closures
//!   are walked lazily, only as far as the diff needs ([`crate::closure`]
//!   says exactly what that sends). With a commit in the request, the
//!   commit must be ingested with that root, and a refused commit is
//!   refused here too.
//! - `GetBlobs` answers each batch in arrival order on its stream and
//!   never reorders within a batch. When the node's half of the stream
//!   fails (a message over the protocol's bound, a broken connection),
//!   the batches after the failure are never answered and the stream
//!   ends with that failure as its status, never as a success.
//! - `GetSegments` starts with a `SegmentsBegin` whose stream id names
//!   the byte stream: a hash of the request, of the frames of the
//!   stream in their order, and of the segments they are cut from. The
//!   frames are part of it because the request and the segments do not
//!   decide them alone: a have root prunes only when the tree store
//!   holds it. A resume whose stream id is not the one the server
//!   would produce now is refused with `FAILED_PRECONDITION` and the
//!   trailer `hr-refused: stream`. Frames go out in the order of the
//!   walk, which is path order, in both modes.
//! - `ResolveRef` with `ingest` set, for a ref or commit the mirror
//!   lacks, runs one upstream fetch before it answers `UNKNOWN`
//!   (fetch-through), then ingests with `Priority::OnDemand`. It waits
//!   for an ingest for nine tenths of the call's `grpc-timeout` and
//!   answers `PENDING` for what has not ended by then. A fetch-through
//!   that has not ended by then fails the call with `UNAVAILABLE`:
//!   whether upstream has the name is not known yet. So does a
//!   fetch-through that failed, for the call that ran it and for every
//!   call that waited behind it and took it as its own. Neither wait
//!   holds a thread, and one fetch-through runs at a time.
//! - `WatchRefs` sends a heartbeat, an event with no ref and the newest
//!   cursor, whenever nothing was published for `ServiceDeps::heartbeat`.
//!   Its patterns are checked before the stream opens
//!   (`crate::refs::check_patterns`); a list that is not one is
//!   `INVALID_ARGUMENT`.
//! - Store reads and closure walks run on blocking threads
//!   (`spawn_blocking`); the async tasks only move bytes.
//! - **Every blocking thread is held as a place.** The producer of
//!   `GetTrees`, of `GetSegments` and of each `GetBlobs` batch runs on
//!   a blocking thread and waits there while the node is slow to read,
//!   as one of [`STREAM_PRODUCERS`]. The lookups of a `ResolveRef`, a
//!   fetch-through and the grant of a `Lease` run on a blocking thread
//!   as one of [`UNARY_PLACES`]. A call waits for a place without a
//!   thread. The runtime has a thread for every place
//!   ([`BLOCKING_THREADS`]), so streams nobody reads cannot keep
//!   `ResolveRef` and `Lease` from a thread, and the other way round.
//!   A producer whose node takes no message for [`STREAM_STALL`] gives
//!   its place up: the stream ends with `UNAVAILABLE` and the node
//!   resumes or asks again. A walk looks at every tree whether its node
//!   is still there, and ends when it is not.
//! - **A stream that fails ends with its status**, after the messages
//!   that were queued before the failure, also when the queue was full
//!   at that moment (`Outbound`). A node that reads a stream to its
//!   end without an error has every message of it.
//! - Every call ends with one `server.rpc` event.

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use hr_api::event::{Event, EventSink, op};
use hr_common::error::{Classify, ErrorKind};
use hr_common::{Counter, Counters};
use hr_core::{ContentId, EntryKind, Oid};
use hr_proto::v1::hyperrepo_server::Hyperrepo;
use hr_proto::v1::{
    BlobBatch, BlobChunk, GetSegmentsRequest, GetTreesRequest, IngestState, LeaseGrant,
    LeaseRequest, LeaseResponse, LeaseState, RefEvent, ResolveRefRequest, ResolveRefResponse,
    Resolved, SegmentChunk, SegmentMode, SegmentsBegin, SegmentsDone, TreeChunk, TreeRecords,
    TreesDone, WatchRefsRequest, segment_chunk, tree_chunk,
};
use tokio::sync::mpsc::error::{SendTimeoutError, TrySendError};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tonic::codegen::tokio_stream::Stream;
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::codegen::{BoxStream, Bytes};
use tonic::metadata::MetadataMap;
use tonic::{Request, Response, Status, Streaming};

use crate::closure::{self, Item};
use crate::ingest::{CommitState, IngestWorker, Priority};
use crate::lease::{Leases, MAX_LEASE};
use crate::refs::{LoggedEvent, RefHub, Replay, check_patterns};
use crate::upkeep::Upkeep;
use crate::{PROCESS, ServerError, nanos, unix_now};

/// Messages a stream may have ready before its producer waits for the
/// node to read: with the message being made, what one slow node holds
/// in memory of a `GetTrees`, `GetBlobs` or `GetSegments` stream. A
/// `WatchRefs` stream holds this queue and one page of its replay
/// (`crate::refs::REPLAY_PAGE`).
const STREAM_QUEUE: usize = 8;

/// Stream producers that run at one time, each on a blocking thread:
/// see the module rules. Proposed, an agent default: no measurement
/// chose it.
pub const STREAM_PRODUCERS: usize = 256;

/// Calls that answer once (`ResolveRef`, `Lease`) whose blocking part
/// runs at one time, each on a blocking thread. Proposed, an agent
/// default: no measurement chose it.
pub const UNARY_PLACES: usize = 256;

/// The blocking threads the server's runtime is built with: one for
/// every place, so that neither kind of call waits for a thread the
/// other kind holds (`crate::server::runtime`). With the two defaults
/// it is tokio's own default.
pub const BLOCKING_THREADS: usize = STREAM_PRODUCERS + UNARY_PLACES;

/// How long a producer waits for a node that takes no message before
/// it ends the stream. Proposed, an agent default: a node that reads
/// at all takes one message of at most a mebibyte in far less.
pub const STREAM_STALL: Duration = Duration::from_secs(60);

/// The request metadata key of a call's deadline, as gRPC defines it.
const META_TIMEOUT: &str = "grpc-timeout";

/// The names of the files git reads ignore rules and attributes from:
/// their blobs travel with a closure delta.
const AUX_NAMES: [&[u8]; 2] = [b".gitignore", b".gitattributes"];

/// What the service is built from.
pub struct ServiceDeps {
    /// The repository's name; a request for another is `NOT_FOUND`.
    pub repository: String,
    /// The git URL nodes fetch history from.
    pub mirror_url: String,
    /// Ingest, and through it the store the service reads
    /// (`IngestWorker::store`).
    pub ingest: Arc<IngestWorker>,
    /// The ref log.
    pub refs: Arc<RefHub>,
    /// The lease table.
    pub leases: Arc<Leases>,
    /// The mirror's refs and the fetch-through.
    pub upkeep: Arc<Upkeep>,
    /// The server's counters (`server.*`).
    pub counters: Arc<Counters>,
    /// The server's event sink.
    pub events: Arc<dyn EventSink>,
    /// How long a `WatchRefs` stream stays silent before a heartbeat.
    pub heartbeat: Duration,
    /// How long a producer waits for a node that takes no message
    /// ([`STREAM_STALL`]).
    pub stall: Duration,
    /// Stream producers that run at one time ([`STREAM_PRODUCERS`]).
    pub producers: usize,
    /// Blocking parts of `ResolveRef` and `Lease` calls that run at one
    /// time ([`UNARY_PLACES`]).
    pub unary: usize,
}

impl std::fmt::Debug for ServiceDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceDeps").field("repository", &self.repository).finish_non_exhaustive()
    }
}

/// Check the version metadata of a call (see the module rules). The
/// first line of every method.
pub fn check_versions(metadata: &MetadataMap) -> Result<(), Status> {
    let stated = |key: &str| {
        metadata.get(key).and_then(|value| value.to_str().ok()).and_then(|text| text.parse().ok())
    };
    let protocol: Option<u32> = stated(hr_proto::META_PROTOCOL_VERSION);
    let format: Option<u32> = stated(hr_proto::META_ACCEPT_STORE_FORMAT);
    if protocol == Some(hr_proto::PROTOCOL_VERSION) && format == Some(hr_store::FORMAT_VERSION) {
        return Ok(());
    }
    let mut status = Status::failed_precondition(format!(
        "this server speaks protocol {} and stores format {}; the call named protocol {protocol:?} \
         and format {format:?}",
        hr_proto::PROTOCOL_VERSION,
        hr_store::FORMAT_VERSION,
    ));
    status.metadata_mut().insert(
        hr_proto::META_REFUSED,
        tonic::metadata::MetadataValue::from_static(hr_proto::REFUSED_VERSION),
    );
    Err(status)
}

/// The gRPC status of a server error: the kind decides the code
/// (design document, section 4.1), and a refused resume carries the
/// trailer `hr-refused: stream`. A failure of the node's half of a
/// stream keeps the code it arrived with.
#[must_use]
pub fn status_of(error: &ServerError) -> Status {
    let message = error.to_string();
    if let ServerError::Inbound { code, .. } = error {
        return Status::new(*code, message);
    }
    let mut status = match error.kind() {
        ErrorKind::Missing => Status::not_found(message),
        ErrorKind::Refused => Status::failed_precondition(message),
        ErrorKind::Invalid => Status::invalid_argument(message),
        ErrorKind::Unavailable => Status::unavailable(message),
        ErrorKind::Unsupported | ErrorKind::NotImplemented => Status::unimplemented(message),
        ErrorKind::Corrupt | ErrorKind::Internal => Status::internal(message),
    };
    if matches!(error, ServerError::StreamGone { .. }) {
        status.metadata_mut().insert(
            hr_proto::META_REFUSED,
            tonic::metadata::MetadataValue::from_static(hr_proto::REFUSED_STREAM),
        );
    }
    status
}

/// A call refused by [`check_versions`], for the event log.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct VersionRefused(String);

impl Classify for VersionRefused {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Refused
    }

    fn code(&self) -> &'static str {
        "server.version"
    }
}

/// Small values of a call's event.
type Fields = Vec<(&'static str, serde_json::Value)>;

/// One call in progress: what its `server.rpc` event needs.
struct Call {
    deps: Arc<ServiceDeps>,
    method: &'static str,
    started: Instant,
}

impl Call {
    fn event(&self) -> Event {
        let mut event =
            Event::ok(PROCESS, op::SERVER_RPC, nanos(unix_now()), nanos(self.started.elapsed()));
        event.fields.insert("method".into(), self.method.into());
        event
    }

    /// The call ended well.
    fn done(self, fields: Fields) {
        let mut event = self.event();
        event.fields.extend(fields.into_iter().map(|(name, value)| (name.to_owned(), value)));
        self.deps.events.emit(&event);
    }

    /// The call failed: the event, and the status for the node.
    fn failed(self, error: &ServerError) -> Status {
        self.deps.events.emit(&self.event().failed(error));
        status_of(error)
    }

    /// The call named other versions than this build's.
    fn refused(self, status: Status) -> Status {
        self.deps.events.emit(&self.event().failed(&VersionRefused(status.message().to_owned())));
        status
    }

    /// The end of a stream's producer: the event, and the status the
    /// stream ends with when it failed ([`Outbound`]).
    fn stream_end(self, result: Result<Fields, ServerError>, end: &StreamEnd) {
        match result {
            Ok(fields) => self.done(fields),
            // The node hung up: nobody reads a status.
            Err(error @ ServerError::Cancelled) => {
                self.failed(&error);
            }
            Err(error) => {
                let status = self.failed(&error);
                *end.lock().unwrap_or_else(PoisonError::into_inner) = Some(status);
            }
        }
    }
}

/// How a stream ends when its producer failed: the status, set before
/// the last sender of the stream's queue is dropped.
type StreamEnd = Arc<Mutex<Option<Status>>>;

/// The outbound half of a stream: the queue its producer fills, and
/// then the status of a producer that failed. A status sent through the
/// queue could be lost: a producer that gives up on a node that does
/// not read finds the queue full, and the node would read the queued
/// messages and then a clean end. Here the status needs no room.
struct Outbound<T> {
    queue: mpsc::Receiver<Result<T, Status>>,
    end: StreamEnd,
}

impl<T> Outbound<T> {
    /// A stream over `queue` and the place its failure is put.
    fn over(queue: mpsc::Receiver<Result<T, Status>>) -> (Outbound<T>, StreamEnd) {
        let end = StreamEnd::default();
        (Outbound { queue, end: Arc::clone(&end) }, end)
    }
}

impl<T> Stream for Outbound<T> {
    type Item = Result<T, Status>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.queue.poll_recv(context) {
            // Every sender is gone and the queue is empty: the stream
            // ends, with the status of its producer if it failed.
            Poll::Ready(None) => {
                let status = self.end.lock().unwrap_or_else(PoisonError::into_inner).take();
                Poll::Ready(status.map(Err))
            }
            other => other,
        }
    }
}

/// The service.
#[derive(Debug, Clone)]
pub struct Service {
    deps: Arc<ServiceDeps>,
    /// The places of the stream producers ([`STREAM_PRODUCERS`]).
    producers: Arc<Semaphore>,
    /// The places of the calls that answer once ([`UNARY_PLACES`]).
    unary: Arc<Semaphore>,
    /// The turn of a fetch-through: one runs at a time, and the calls
    /// behind it wait here without a thread.
    fetch_turn: Arc<tokio::sync::Mutex<()>>,
}

/// One item of a `ResolveRef` answer while it is worked out: asked for
/// by ref name, or by commit id with an empty name.
struct Row {
    name: String,
    commit: Option<Oid>,
    state: CommitState,
}

impl Service {
    /// A service over its dependencies.
    #[must_use]
    pub fn new(deps: ServiceDeps) -> Service {
        let (producers, unary) = (deps.producers, deps.unary);
        Service {
            deps: Arc::new(deps),
            producers: Arc::new(Semaphore::new(producers)),
            unary: Arc::new(Semaphore::new(unary)),
            fetch_turn: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn call(&self, method: &'static str) -> Call {
        Call { deps: Arc::clone(&self.deps), method, started: Instant::now() }
    }

    /// What the mirror and the commit table say about `rows` now, on a
    /// blocking thread: a ref's commit as of the last fetch, and each
    /// commit's state without ingesting.
    async fn look(&self, mut rows: Vec<Row>) -> Result<Vec<Row>, ServerError> {
        let deps = Arc::clone(&self.deps);
        placed(&self.unary, move || {
            for row in &mut rows {
                if !row.name.is_empty() {
                    row.commit = deps.upkeep.resolve(&row.name);
                }
                row.state = match &row.commit {
                    Some(commit) => deps.ingest.state(commit)?,
                    None => CommitState::Unknown,
                };
            }
            Ok(rows)
        })
        .await
    }

    /// One fetch from upstream on behalf of a call, unless a fetch has
    /// started since the call began to wait. The fetch runs in a task
    /// of its own: a call that stops waiting (its deadline, a node that
    /// left) does not take the turn away from under a running fetch.
    async fn fetch_through(&self, answer_by: Option<Instant>) -> Result<(), ServerError> {
        let seen = self.deps.upkeep.fetches();
        let (deps, unary, turn) =
            (Arc::clone(&self.deps), Arc::clone(&self.unary), Arc::clone(&self.fetch_turn));
        let fetch = tokio::spawn(async move {
            let _turn = turn.lock().await;
            placed(&unary, move || {
                deps.upkeep.fetch_after(seen)?;
                // What arrived may be a watched ref: let the loop
                // publish it.
                deps.upkeep.poke();
                Ok(())
            })
            .await
        });
        let joined = match answer_by {
            None => fetch.await,
            Some(deadline) => match tokio::time::timeout_at(deadline.into(), fetch).await {
                Ok(joined) => joined,
                Err(_) => {
                    return Err(ServerError::Git {
                        args: "fetch".into(),
                        detail: "the fetch from upstream this call waits for did not end within \
                                 the call's deadline"
                            .into(),
                    });
                }
            },
        };
        joined.unwrap_or_else(|error| {
            Err(ServerError::Task { what: "a fetch-through", detail: error.to_string() })
        })
    }

    /// The body of `ResolveRef`.
    async fn resolve(
        &self,
        request: ResolveRefRequest,
        answer_by: Option<Instant>,
    ) -> Result<ResolveRefResponse, ServerError> {
        let deps = &self.deps;
        check_repository(deps, &request.repository)?;
        let commits = hr_proto::oids("commits", &request.commits)?;
        let by_name = request.refs.iter().map(|name| (name.clone(), None));
        let by_id = commits.iter().map(|commit| (String::new(), Some(*commit)));
        let rows = by_name
            .chain(by_id)
            .map(|(name, commit)| Row { name, commit, state: CommitState::Unknown })
            .collect();
        let mut rows = self.look(rows).await?;
        // At most one fetch-through per call, however many names are new.
        if request.ingest && rows.iter().any(|row| row.state == CommitState::Unknown) {
            self.fetch_through(answer_by).await?;
            rows = self.look(rows).await?;
        }
        if request.ingest {
            for row in &mut rows {
                if let (CommitState::Pending, Some(commit)) = (&row.state, &row.commit) {
                    row.state =
                        deps.ingest.ensure_async(commit, Priority::OnDemand, answer_by).await?;
                }
            }
        }
        let items = rows.into_iter().map(|row| resolved(&row.name, row.commit, row.state));
        Ok(ResolveRefResponse { server: Some(server_info(deps)), items: items.collect() })
    }
}

/// Run blocking work on a blocking thread as one of `places`: the
/// producer of a stream or of one batch of it ([`STREAM_PRODUCERS`]),
/// or the blocking part of a call that answers once
/// ([`UNARY_PLACES`]). Waiting for a place holds no thread.
async fn placed<T: Send + 'static>(
    places: &Arc<Semaphore>,
    work: impl FnOnce() -> Result<T, ServerError> + Send + 'static,
) -> Result<T, ServerError> {
    let place: OwnedSemaphorePermit = match Arc::clone(places).acquire_owned().await {
        Ok(place) => place,
        // The semaphore is never closed.
        Err(error) => {
            return Err(ServerError::Task { what: "a place", detail: error.to_string() });
        }
    };
    blocking(move || {
        // The place is given up when the work ends, on its thread.
        let _place = place;
        work()
    })
    .await
}

fn server_info(deps: &ServiceDeps) -> hr_proto::v1::ServerInfo {
    hr_proto::v1::ServerInfo {
        protocol_version: hr_proto::PROTOCOL_VERSION,
        store_format_version: hr_store::FORMAT_VERSION,
        mirror_url: deps.mirror_url.clone(),
        server_version: env!("CARGO_PKG_VERSION").to_owned(),
    }
}

fn check_repository(deps: &ServiceDeps, repository: &str) -> Result<(), ServerError> {
    if repository == deps.repository {
        Ok(())
    } else {
        Err(ServerError::Unknown { what: "repository", name: repository.to_owned() })
    }
}

fn id_bytes(oid: &Oid) -> Bytes {
    Bytes::copy_from_slice(oid.as_bytes())
}

/// When a call that waits must answer: nine tenths into the bound the
/// node stated in `grpc-timeout`, so that the answer arrives inside it.
fn answer_by(metadata: &MetadataMap, started: Instant) -> Option<Instant> {
    let text = metadata.get(META_TIMEOUT)?.to_str().ok()?;
    let (digits, unit) = text.split_at_checked(text.len().checked_sub(1)?)?;
    let value: u64 = digits.parse().ok()?;
    let bound = match unit {
        "H" => Duration::from_secs(value.saturating_mul(3600)),
        "M" => Duration::from_secs(value.saturating_mul(60)),
        "S" => Duration::from_secs(value),
        "m" => Duration::from_millis(value),
        "u" => Duration::from_micros(value),
        "n" => Duration::from_nanos(value),
        _ => return None,
    };
    started.checked_add(bound / 10 * 9)
}

/// Run a store walk or a subprocess on a blocking thread. Only through
/// [`placed`]: the runtime has a thread for every place and no more.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ServerError> + Send + 'static,
) -> Result<T, ServerError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) => Err(ServerError::Task { what: "a blocking task", detail: error.to_string() }),
    }
}

/// Send one message of a stream from a blocking thread. Waits while the
/// node is slow, for the service's stall bound at most
/// ([`STREAM_STALL`]); fails when it left.
fn send<T>(
    deps: &ServiceDeps,
    tx: &mpsc::Sender<Result<T, Status>>,
    message: T,
) -> Result<(), ServerError> {
    send_within(tx, message, deps.stall)
}

/// [`send`] with the bound stated: a node that makes no room for one
/// message within `stall` loses the stream ([`ServerError::Stalled`]).
/// Must run on a blocking thread of a runtime.
fn send_within<T>(
    tx: &mpsc::Sender<Result<T, Status>>,
    message: T,
    stall: Duration,
) -> Result<(), ServerError> {
    let message = match tx.try_send(Ok(message)) {
        Ok(()) => return Ok(()),
        Err(TrySendError::Closed(_)) => return Err(ServerError::Cancelled),
        Err(TrySendError::Full(message)) => message,
    };
    // The queue is full: this thread waits for the node.
    let waited = tokio::runtime::Handle::current().block_on(tx.send_timeout(message, stall));
    match waited {
        Ok(()) => Ok(()),
        Err(SendTimeoutError::Closed(_)) => Err(ServerError::Cancelled),
        Err(SendTimeoutError::Timeout(_)) => Err(ServerError::Stalled { waited: stall }),
    }
}

/// The failure of the node's half of a stream, as the server's error.
/// A node that cancelled is a node that left.
fn inbound(status: &Status) -> ServerError {
    match status.code() {
        tonic::Code::Cancelled => ServerError::Cancelled,
        code => ServerError::Inbound { code, detail: status.message().to_owned() },
    }
}

fn resolved(name: &str, commit: Option<Oid>, state: CommitState) -> Resolved {
    let (state, root_tree, refusal) = match state {
        CommitState::Ingested(root_tree) => (IngestState::Ingested, Some(root_tree), String::new()),
        CommitState::Pending => (IngestState::Pending, None, String::new()),
        CommitState::Unknown => (IngestState::Unknown, None, String::new()),
        CommitState::Refused(reason) => (IngestState::Refused, None, reason),
    };
    Resolved {
        r#ref: name.to_owned(),
        commit: commit.as_ref().map(id_bytes).unwrap_or_default(),
        root_tree: root_tree.as_ref().map(id_bytes).unwrap_or_default(),
        state: state as i32,
        refusal,
    }
}

fn wire_event(event: LoggedEvent) -> RefEvent {
    RefEvent {
        cursor: event.cursor,
        r#ref: event.name,
        old_commit: event.old.as_ref().map(id_bytes).unwrap_or_default(),
        new_commit: event.new.as_ref().map(id_bytes).unwrap_or_default(),
        root_tree: event.root_tree.as_ref().map(id_bytes).unwrap_or_default(),
        ingested_unix_ms: event.ingested_unix_ms,
        reset: false,
    }
}

/// The body of a `WatchRefs` stream. Returns the events sent when the
/// node hangs up or the server stops ([`RefHub::close`]).
async fn watch(
    deps: &ServiceDeps,
    request: WatchRefsRequest,
    tx: &mpsc::Sender<Result<RefEvent, Status>>,
) -> u64 {
    let mut wake = deps.refs.subscribe();
    let mut cursor = request.cursor;
    let mut sent = 0u64;
    loop {
        // Mark the hub's state as seen before reading it: a publish or
        // a close after this line ends the wait below.
        wake.borrow_and_update();
        if deps.refs.is_closed() {
            // The server is stopping: the stream ends, and the node
            // opens it again at its cursor.
            return sent;
        }
        let (events, head) = match deps.refs.replay(cursor, &request.patterns) {
            Replay::Events { events, head } => (events, head),
            Replay::Reset { head } => {
                let reset = RefEvent { cursor: head, reset: true, ..RefEvent::default() };
                if tx.send(Ok(reset)).await.is_err() {
                    return sent;
                }
                (Vec::new(), head)
            }
        };
        for event in events {
            if tx.send(Ok(wire_event(event))).await.is_err() {
                return sent;
            }
            sent += 1;
        }
        cursor = head;
        // A replay comes in pages: one that did not reach the newest
        // event is followed by the next, without a wait.
        if cursor < deps.refs.head() {
            continue;
        }
        loop {
            match tokio::time::timeout(deps.heartbeat, wake.changed()).await {
                Ok(Ok(())) => break,
                // The hub is gone: the server is stopping.
                Ok(Err(_)) => return sent,
                Err(_) => {
                    let heartbeat = RefEvent { cursor, ..RefEvent::default() };
                    if tx.send(Ok(heartbeat)).await.is_err() {
                        return sent;
                    }
                }
            }
        }
    }
}

/// The body of a `GetTrees` stream.
fn send_trees(
    deps: &ServiceDeps,
    request: &GetTreesRequest,
    tx: &mpsc::Sender<Result<TreeChunk, Status>>,
) -> Result<Fields, ServerError> {
    // A node that left while its call waited for a place gets no walk.
    if tx.is_closed() {
        return Err(ServerError::Cancelled);
    }
    check_repository(deps, &request.repository)?;
    let root = hr_proto::oid("root_tree", &request.root_tree)?;
    let haves = hr_proto::have_roots(&request.have_roots)?;
    let commit = hr_proto::optional_oid("commit", &request.commit)?;
    if let Some(commit) = &commit {
        match deps.ingest.state(commit)? {
            CommitState::Ingested(tree) if tree == root => {}
            CommitState::Ingested(tree) => {
                return Err(ServerError::Invalid {
                    field: "commit",
                    reason: format!("the root tree of {commit} is {tree}, not {root}"),
                });
            }
            CommitState::Refused(reason) => {
                return Err(ServerError::Refused { commit: commit.to_string(), reason });
            }
            CommitState::Pending | CommitState::Unknown => {
                return Err(ServerError::Unknown {
                    what: "ingested commit",
                    name: commit.to_string(),
                });
            }
        }
    }
    let store = deps.ingest.store();
    let trees = store.trees().snapshot();
    let mut pending: Vec<Bytes> = Vec::new();
    let mut pending_bytes = 0usize;
    let mut records = 0u64;
    let mut wire_bytes = 0u64;
    let mut aux: Vec<ContentId> = Vec::new();
    let mut aux_seen: HashSet<ContentId> = HashSet::new();
    let flush = |pending: &mut Vec<Bytes>| {
        let part = tree_chunk::Part::Trees(TreeRecords { records: std::mem::take(pending) });
        send(deps, tx, TreeChunk { part: Some(part) })
    };
    closure::walk(&trees, &root, &haves, &mut |item| {
        match item {
            Item::Tree(view) => {
                // A walk nobody waits for ends here, not at its end.
                if tx.is_closed() {
                    return Err(ServerError::Cancelled);
                }
                let record = view.as_bytes();
                pending.push(Bytes::copy_from_slice(record));
                pending_bytes += record.len();
                wire_bytes += record.len() as u64;
                records += 1;
                if pending_bytes >= hr_proto::CHUNK_BYTES {
                    pending_bytes = 0;
                    flush(&mut pending)?;
                }
            }
            Item::File(entry) => {
                if commit.is_some()
                    && entry.kind() == EntryKind::File
                    && AUX_NAMES.contains(&entry.name())
                    && let Some(id) = entry.content_id()
                    && aux_seen.insert(id)
                {
                    aux.push(id);
                }
            }
        }
        Ok(())
    })?;
    if !pending.is_empty() {
        flush(&mut pending)?;
    }
    // Whole frames per message: an ignore or attribute file is small.
    let blobs = store.blobs().snapshot();
    let mut frames = Vec::new();
    for id in &aux {
        let frame = blobs.frame(id)?;
        if !frames.is_empty() && frames.len() + frame.as_bytes().len() > hr_proto::CHUNK_BYTES {
            let part = tree_chunk::Part::AuxFrames(std::mem::take(&mut frames).into());
            send(deps, tx, TreeChunk { part: Some(part) })?;
        }
        frames.extend_from_slice(frame.as_bytes());
        wire_bytes += frame.as_bytes().len() as u64;
    }
    if !frames.is_empty() {
        send(deps, tx, TreeChunk { part: Some(tree_chunk::Part::AuxFrames(frames.into())) })?;
    }
    let aux_blobs = aux.len() as u64;
    let done = tree_chunk::Part::Done(TreesDone { records, aux_blobs });
    send(deps, tx, TreeChunk { part: Some(done) })?;
    Ok(vec![
        ("records", records.into()),
        ("aux_blobs", aux_blobs.into()),
        ("have_roots", haves.len().into()),
        ("wire_bytes", wire_bytes.into()),
    ])
}

/// Answer one `BlobBatch`: its frames in request order, then the ids
/// the store lacks, on the last chunk. Returns frames sent and ids
/// missing.
fn send_batch(
    deps: &ServiceDeps,
    batch: &BlobBatch,
    tx: &mpsc::Sender<Result<BlobChunk, Status>>,
) -> Result<(u64, u64), ServerError> {
    let ids = hr_proto::content_ids(&batch.blob_oids, &batch.lfs_ids)?;
    let blobs = deps.ingest.store().blobs().snapshot();
    let chunk = |frames: Vec<u8>| BlobChunk {
        batch_id: batch.batch_id,
        frames: frames.into(),
        ..BlobChunk::default()
    };
    let mut pending = Vec::new();
    let mut missing = Vec::new();
    let mut sent = 0u64;
    for id in &ids {
        let frame = match blobs.frame(id) {
            Ok(frame) => frame.as_bytes(),
            Err(error) if error.is_missing() => {
                missing.push(*id);
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        sent += 1;
        if !pending.is_empty() && pending.len() + frame.len() > hr_proto::CHUNK_BYTES {
            send(deps, tx, chunk(std::mem::take(&mut pending)))?;
        }
        if frame.len() <= hr_proto::CHUNK_BYTES {
            pending.extend_from_slice(frame);
            continue;
        }
        // A frame that alone exceeds the chunk size is the only one cut
        // across messages. Its last piece stays pending, so that the
        // batch's last chunk is never empty for nothing.
        let mut pieces = frame.chunks(hr_proto::CHUNK_BYTES).peekable();
        while let Some(piece) = pieces.next() {
            if pieces.peek().is_some() {
                send(deps, tx, chunk(piece.to_vec()))?;
            } else {
                pending.extend_from_slice(piece);
            }
        }
    }
    let (missing_blob_oids, missing_lfs_ids) = hr_proto::pack_content_ids(&missing);
    send(
        deps,
        tx,
        BlobChunk {
            missing_blob_oids: missing_blob_oids.into(),
            missing_lfs_ids: missing_lfs_ids.into(),
            last: true,
            ..chunk(pending)
        },
    )?;
    Ok((sent, missing.len() as u64))
}

/// The id of the byte stream a `GetSegments` request names now: a hash
/// of the request, of the frames the walk found, in their order, and of
/// the segments the frames are cut from. Any change to the segments (an
/// ingest that wrote a blob, a compaction) is another stream, and so is
/// any change to what the walk sends (a have root the tree store took
/// since).
fn stream_id(
    mode: SegmentMode,
    root: &Oid,
    haves: &[Oid],
    frames: &[ContentId],
    segments: &[hr_store::SegmentInfo],
) -> Vec<u8> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"hyperrepo.v1 segment stream\0");
    hasher.update(&(mode as i32).to_le_bytes());
    hasher.update(root.as_bytes());
    // The stream does not depend on the order the node named its roots.
    let mut haves = haves.to_vec();
    haves.sort_unstable();
    hasher.update(&(haves.len() as u64).to_le_bytes());
    for have in &haves {
        hasher.update(have.as_bytes());
    }
    hasher.update(&(frames.len() as u64).to_le_bytes());
    for frame in frames {
        // The two kinds of id have two lengths; the tag keeps a blob
        // and an LFS object apart all the same.
        match frame {
            ContentId::Blob(oid) => hasher.update(b"b").update(oid.as_bytes()),
            ContentId::Lfs(sha) => hasher.update(b"l").update(sha.as_bytes()),
        };
    }
    for segment in segments {
        hasher.update(&segment.number.to_le_bytes());
        hasher.update(&segment.frames.to_le_bytes());
        hasher.update(&segment.file_bytes.to_le_bytes());
    }
    hasher.finalize().as_bytes().to_vec()
}

/// The body of a `GetSegments` stream.
fn send_segments(
    deps: &ServiceDeps,
    request: &GetSegmentsRequest,
    tx: &mpsc::Sender<Result<SegmentChunk, Status>>,
) -> Result<Fields, ServerError> {
    // A node that left while its call waited for a place gets no walk.
    if tx.is_closed() {
        return Err(ServerError::Cancelled);
    }
    check_repository(deps, &request.repository)?;
    let root = hr_proto::oid("root_tree", &request.root_tree)?;
    let mode = SegmentMode::try_from(request.mode).unwrap_or(SegmentMode::Unspecified);
    let haves = match mode {
        SegmentMode::Delta => hr_proto::have_roots(&request.have_roots)?,
        SegmentMode::Checkpoint => Vec::new(),
        SegmentMode::Unspecified => {
            return Err(ServerError::Invalid {
                field: "mode",
                reason: format!("{} is not a segment mode this server knows", request.mode),
            });
        }
    };
    if request.offset > 0 && request.stream_id.is_empty() {
        return Err(ServerError::Invalid {
            field: "stream_id",
            reason: "a resume names the stream it continues".into(),
        });
    }
    let store = deps.ingest.store();
    let trees = store.trees().snapshot();
    let blobs = store.blobs().snapshot();
    // The frames of the stream, each once, in the order of the walk.
    let mut ids: Vec<ContentId> = Vec::new();
    let mut seen: HashSet<ContentId> = HashSet::new();
    closure::walk(&trees, &root, &haves, &mut |item| {
        match item {
            // A walk nobody waits for ends here, not at its end.
            Item::Tree(_) if tx.is_closed() => return Err(ServerError::Cancelled),
            Item::Tree(_) => {}
            Item::File(entry) => {
                if let Some(id) = entry.content_id()
                    && seen.insert(id)
                {
                    ids.push(id);
                }
            }
        }
        Ok(())
    })?;
    drop(seen);
    let id = stream_id(mode, &root, &haves, &ids, &blobs.segments());
    if request.offset > 0 && request.stream_id != id {
        return Err(ServerError::StreamGone {
            reason: "the store's segments, or what the store holds of the have roots, changed \
                     since the stream began",
        });
    }
    let begin = segment_chunk::Part::Begin(SegmentsBegin { stream_id: id.into() });
    send(deps, tx, SegmentChunk { part: Some(begin) })?;
    let mut pending: Vec<u8> = Vec::new();
    let mut position = 0u64;
    let mut sent_bytes = 0u64;
    for id in &ids {
        let frame = blobs.frame(id)?.as_bytes();
        let start = position;
        position += frame.len() as u64;
        if position <= request.offset {
            continue;
        }
        // The first frame of a resume may start inside the skipped part.
        let skip = usize::try_from(request.offset.saturating_sub(start)).unwrap_or(frame.len());
        let rest = frame.get(skip..).unwrap_or_default();
        pending.extend_from_slice(rest);
        sent_bytes += rest.len() as u64;
        if pending.len() >= hr_proto::SEGMENT_CHUNK_BYTES {
            let part = segment_chunk::Part::Frames(std::mem::take(&mut pending).into());
            send(deps, tx, SegmentChunk { part: Some(part) })?;
        }
    }
    if request.offset > position {
        return Err(ServerError::Invalid {
            field: "offset",
            reason: format!("{} is past the end of a stream of {position} bytes", request.offset),
        });
    }
    if !pending.is_empty() {
        send(deps, tx, SegmentChunk { part: Some(segment_chunk::Part::Frames(pending.into())) })?;
    }
    let frames = ids.len() as u64;
    let done = segment_chunk::Part::Done(SegmentsDone { frames, bytes: position });
    send(deps, tx, SegmentChunk { part: Some(done) })?;
    Ok(vec![
        ("frames", frames.into()),
        ("stream_bytes", position.into()),
        ("sent_bytes", sent_bytes.into()),
        ("offset", request.offset.into()),
    ])
}

fn lease(deps: &ServiceDeps, request: &LeaseRequest) -> Result<LeaseResponse, ServerError> {
    check_repository(deps, &request.repository)?;
    if request.node.is_empty() {
        return Err(ServerError::Invalid {
            field: "node",
            reason: "a lease names its node".into(),
        });
    }
    let commits = hr_proto::oids("commits", &request.commits)?;
    // An unset duration is the longest lease, never a release.
    let duration = match request.duration_secs {
        0 => MAX_LEASE,
        secs => Duration::from_secs(secs),
    };
    let granted = deps.leases.grant(&request.node, &commits, duration, unix_now().as_secs())?;
    let grants = commits
        .iter()
        .zip(granted)
        .map(|(commit, kept_until)| LeaseGrant {
            commit: id_bytes(commit),
            state: match kept_until {
                Some(_) => LeaseState::Granted,
                None => LeaseState::UnknownCommit,
            } as i32,
            kept_until_unix_secs: kept_until.unwrap_or_default(),
        })
        .collect();
    Ok(LeaseResponse { grants })
}

#[tonic::async_trait]
impl Hyperrepo for Service {
    type WatchRefsStream = BoxStream<RefEvent>;
    type GetTreesStream = BoxStream<TreeChunk>;
    type GetBlobsStream = BoxStream<BlobChunk>;
    type GetSegmentsStream = BoxStream<SegmentChunk>;

    async fn resolve_ref(
        &self,
        request: Request<ResolveRefRequest>,
    ) -> Result<Response<ResolveRefResponse>, Status> {
        let call = self.call("ResolveRef");
        if let Err(refused) = check_versions(request.metadata()) {
            return Err(call.refused(refused));
        }
        self.deps.counters.inc(Counter::ServerResolveCalls);
        let answer_by = answer_by(request.metadata(), call.started);
        let request = request.into_inner();
        match self.resolve(request, answer_by).await {
            Ok(response) => {
                call.done(vec![("items", response.items.len().into())]);
                Ok(Response::new(response))
            }
            Err(error) => Err(call.failed(&error)),
        }
    }

    async fn watch_refs(
        &self,
        request: Request<WatchRefsRequest>,
    ) -> Result<Response<Self::WatchRefsStream>, Status> {
        let call = self.call("WatchRefs");
        if let Err(refused) = check_versions(request.metadata()) {
            return Err(call.refused(refused));
        }
        let request = request.into_inner();
        let checked = check_repository(&self.deps, &request.repository)
            .and_then(|()| check_patterns("patterns", &request.patterns));
        if let Err(error) = checked {
            return Err(call.failed(&error));
        }
        let (tx, rx) = mpsc::channel(STREAM_QUEUE);
        let deps = Arc::clone(&self.deps);
        tokio::spawn(async move {
            let sent = watch(&deps, request, &tx).await;
            call.done(vec![("events", sent.into())]);
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn get_trees(
        &self,
        request: Request<GetTreesRequest>,
    ) -> Result<Response<Self::GetTreesStream>, Status> {
        let call = self.call("GetTrees");
        if let Err(refused) = check_versions(request.metadata()) {
            return Err(call.refused(refused));
        }
        self.deps.counters.inc(Counter::ServerTreeCalls);
        let request = request.into_inner();
        let (tx, rx) = mpsc::channel(STREAM_QUEUE);
        let (stream, end) = Outbound::over(rx);
        let (deps, producers) = (Arc::clone(&self.deps), Arc::clone(&self.producers));
        tokio::spawn(async move {
            let producer = tx.clone();
            let result = placed(&producers, move || send_trees(&deps, &request, &producer)).await;
            // The status first, then the last sender goes.
            call.stream_end(result, &end);
            drop(tx);
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn get_blobs(
        &self,
        request: Request<Streaming<BlobBatch>>,
    ) -> Result<Response<Self::GetBlobsStream>, Status> {
        let call = self.call("GetBlobs");
        if let Err(refused) = check_versions(request.metadata()) {
            return Err(call.refused(refused));
        }
        let mut batches = request.into_inner();
        let (tx, rx) = mpsc::channel(STREAM_QUEUE);
        let (stream, end) = Outbound::over(rx);
        let (deps, producers) = (Arc::clone(&self.deps), Arc::clone(&self.producers));
        tokio::spawn(async move {
            let mut counts = (0u64, 0u64, 0u64);
            let result = loop {
                // Batches are answered one at a time, in arrival order.
                let batch = match batches.message().await {
                    Ok(Some(batch)) => batch,
                    // The node closed its half: every batch was answered.
                    Ok(None) => break Ok(()),
                    // Its half failed: whatever it sent after this was
                    // not read, and the stream must not end well.
                    Err(status) => break Err(inbound(&status)),
                };
                // The first message names the repository; later ones
                // leave it empty.
                if counts.0 == 0
                    && let Err(error) = check_repository(&deps, &batch.repository)
                {
                    break Err(error);
                }
                counts.0 += 1;
                deps.counters.inc(Counter::ServerBlobBatches);
                let (producer, shared) = (tx.clone(), Arc::clone(&deps));
                match placed(&producers, move || send_batch(&shared, &batch, &producer)).await {
                    Ok((frames, missing)) => {
                        counts.1 += frames;
                        counts.2 += missing;
                    }
                    Err(error) => break Err(error),
                }
            };
            let fields = vec![
                ("batches", counts.0.into()),
                ("frames", counts.1.into()),
                ("missing", counts.2.into()),
            ];
            // The status first, then the last sender goes.
            call.stream_end(result.map(|()| fields), &end);
            drop(tx);
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn get_segments(
        &self,
        request: Request<GetSegmentsRequest>,
    ) -> Result<Response<Self::GetSegmentsStream>, Status> {
        let call = self.call("GetSegments");
        if let Err(refused) = check_versions(request.metadata()) {
            return Err(call.refused(refused));
        }
        self.deps.counters.inc(Counter::ServerSegmentCalls);
        let request = request.into_inner();
        let (tx, rx) = mpsc::channel(STREAM_QUEUE);
        let (stream, end) = Outbound::over(rx);
        let (deps, producers) = (Arc::clone(&self.deps), Arc::clone(&self.producers));
        tokio::spawn(async move {
            let producer = tx.clone();
            let result =
                placed(&producers, move || send_segments(&deps, &request, &producer)).await;
            // The status first, then the last sender goes.
            call.stream_end(result, &end);
            drop(tx);
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn lease(
        &self,
        request: Request<LeaseRequest>,
    ) -> Result<Response<LeaseResponse>, Status> {
        let call = self.call("Lease");
        if let Err(refused) = check_versions(request.metadata()) {
            return Err(call.refused(refused));
        }
        self.deps.counters.inc(Counter::ServerLeaseCalls);
        let request = request.into_inner();
        let deps = Arc::clone(&self.deps);
        match placed(&self.unary, move || lease(&deps, &request)).await {
            Ok(response) => {
                call.done(vec![("commits", response.grants.len().into())]);
                Ok(Response::new(response))
            }
            Err(error) => Err(call.failed(&error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use tonic::Code;
    use tonic::metadata::MetadataValue;

    use super::*;

    fn metadata(protocol: Option<u32>, format: Option<u32>) -> MetadataMap {
        let mut map = MetadataMap::new();
        if let Some(protocol) = protocol {
            map.insert(hr_proto::META_PROTOCOL_VERSION, MetadataValue::from(protocol));
        }
        if let Some(format) = format {
            map.insert(hr_proto::META_ACCEPT_STORE_FORMAT, MetadataValue::from(format));
        }
        map
    }

    #[test]
    fn the_answer_deadline_is_inside_the_bound_of_the_call() {
        let started = Instant::now();
        let with = |timeout: &'static str| {
            let mut map = MetadataMap::new();
            map.insert(META_TIMEOUT, MetadataValue::from_static(timeout));
            answer_by(&map, started).map(|deadline| deadline - started)
        };
        assert_eq!(with("10S"), Some(Duration::from_secs(9)));
        assert_eq!(with("500m"), Some(Duration::from_millis(450)));
        assert_eq!(with("2M"), Some(Duration::from_secs(108)));
        assert_eq!(with("1H"), Some(Duration::from_secs(3240)));
        assert_eq!(with("1000u"), Some(Duration::from_micros(900)));
        assert_eq!(with("soon"), None);
        assert_eq!(with("S"), None);
        assert_eq!(answer_by(&MetadataMap::new(), started), None);
    }

    #[test]
    fn a_status_follows_the_kind_and_a_refused_resume_says_so() {
        let unknown = ServerError::Unknown { what: "repository", name: "other".into() };
        assert_eq!(status_of(&unknown).code(), Code::NotFound);
        let refused = ServerError::Refused { commit: "abc".into(), reason: "eol=crlf".into() };
        let status = status_of(&refused);
        assert_eq!(status.code(), Code::FailedPrecondition);
        assert!(status.metadata().get(hr_proto::META_REFUSED).is_none());
        let invalid = ServerError::Request(hr_proto::oid("root_tree", &[0; 3]).unwrap_err());
        assert_eq!(status_of(&invalid).code(), Code::InvalidArgument);
        let gone = status_of(&ServerError::StreamGone { reason: "rewritten" });
        assert_eq!(gone.code(), Code::FailedPrecondition);
        assert_eq!(gone.metadata().get(hr_proto::META_REFUSED).unwrap(), hr_proto::REFUSED_STREAM);
        assert_eq!(status_of(&ServerError::Stopping).code(), Code::Unavailable);
    }

    #[test]
    fn a_failure_of_the_nodes_half_keeps_its_code() {
        let too_large = inbound(&Status::out_of_range("a message of 70 MiB"));
        assert_eq!(too_large.kind(), ErrorKind::Invalid);
        let status = status_of(&too_large);
        assert_eq!(status.code(), Code::OutOfRange);
        assert!(status.message().contains("a message of 70 MiB"), "{}", status.message());
        let broken = inbound(&Status::unknown("connection reset"));
        assert_eq!((broken.kind(), broken.code()), (ErrorKind::Unavailable, "server.inbound"));
        assert_eq!(status_of(&broken).code(), Code::Unknown);
        assert!(matches!(inbound(&Status::cancelled("gone")), ServerError::Cancelled));
    }

    /// A producer waits for a node that does not read, on its blocking
    /// thread, for the bound it is given and no longer.
    #[test]
    fn a_producer_gives_up_on_a_node_that_takes_no_message() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::channel::<Result<u32, Status>>(2);
        let stall = Duration::from_millis(200);
        let (stalled, took) = runtime.block_on(async {
            let producer = tx.clone();
            blocking(move || {
                // The queue takes two messages without a reader.
                send_within(&producer, 1, stall)?;
                send_within(&producer, 2, stall)?;
                let started = Instant::now();
                Ok((send_within(&producer, 3, stall), started.elapsed()))
            })
            .await
            .unwrap()
        });
        assert!(matches!(stalled, Err(ServerError::Stalled { waited }) if waited == stall));
        assert!(took >= stall && took < Duration::from_secs(20), "waited {took:?}");
        let error = stalled.unwrap_err();
        assert_eq!((error.kind(), error.code()), (ErrorKind::Unavailable, "server.stalled"));
        assert_eq!(status_of(&error).code(), Code::Unavailable);

        // A node that reads in time gets every message, in order.
        let reader = runtime.spawn(async move {
            let mut got = Vec::new();
            while let Some(Ok(message)) = rx.recv().await {
                tokio::time::sleep(Duration::from_millis(5)).await;
                got.push(message);
            }
            got
        });
        runtime.block_on(async {
            let producer = tx.clone();
            blocking(move || (10..20).try_for_each(|n| send_within(&producer, n, stall)))
                .await
                .unwrap();
        });
        // A node that left: the producer is told at once.
        drop(tx);
        let got = runtime.block_on(reader).unwrap();
        assert_eq!(got, [1, 2].into_iter().chain(10..20).collect::<Vec<u32>>());
        let (tx, rx) = mpsc::channel::<Result<u32, Status>>(1);
        drop(rx);
        let gone = runtime.block_on(blocking(move || Ok(send_within(&tx, 1, stall)))).unwrap();
        assert!(matches!(gone, Err(ServerError::Cancelled)));
    }

    /// The status of a producer that failed reaches the node behind the
    /// messages that were queued, also when the queue was full when the
    /// producer gave up; a producer that ended well ends the stream
    /// without one.
    #[test]
    fn a_failed_stream_ends_with_its_status_behind_a_full_queue() {
        use tonic::codegen::tokio_stream::StreamExt;
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (tx, rx) = mpsc::channel::<Result<u32, Status>>(2);
        let (mut stream, end) = Outbound::over(rx);
        tx.try_send(Ok(1)).unwrap();
        tx.try_send(Ok(2)).unwrap();
        assert!(matches!(tx.try_send(Ok(3)), Err(TrySendError::Full(_))), "the queue is full");
        *end.lock().unwrap() = Some(status_of(&ServerError::Stalled { waited: STREAM_STALL }));
        drop(tx);
        runtime.block_on(async {
            assert_eq!(stream.next().await.unwrap().unwrap(), 1);
            assert_eq!(stream.next().await.unwrap().unwrap(), 2);
            let status = stream.next().await.unwrap().unwrap_err();
            assert_eq!(status.code(), Code::Unavailable);
            assert!(stream.next().await.is_none(), "nothing follows the status");
        });

        let (tx, rx) = mpsc::channel::<Result<u32, Status>>(2);
        let (mut stream, _end) = Outbound::over(rx);
        tx.try_send(Ok(7)).unwrap();
        drop(tx);
        runtime.block_on(async {
            assert_eq!(stream.next().await.unwrap().unwrap(), 7);
            assert!(stream.next().await.is_none(), "a producer that ended well");
        });
    }

    /// The places of the stream producers: a producer beyond them waits
    /// without a thread and starts when one ends.
    #[test]
    fn a_producer_beyond_the_places_waits_for_one() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let places = Arc::new(Semaphore::new(2));
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Arc::new(std::sync::Mutex::new(held));
        runtime.block_on(async {
            // Two producers take the two places and stay.
            let mut staying = Vec::new();
            for _ in 0..2 {
                let (places, held) = (Arc::clone(&places), Arc::clone(&held));
                staying.push(tokio::spawn(async move {
                    placed(&places, move || {
                        let _ = held.lock().unwrap().recv();
                        Ok(())
                    })
                    .await
                }));
            }
            while places.available_permits() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // A third waits; blocking work that is not a producer runs.
            let third = tokio::spawn({
                let places = Arc::clone(&places);
                async move { placed(&places, || Ok(7)).await }
            });
            // Work of another kind has places of its own.
            let others = Arc::new(Semaphore::new(1));
            assert_eq!(placed(&others, || Ok(1)).await.unwrap(), 1);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!third.is_finished(), "a third producer ran beside two that hold the places");
            release.send(()).unwrap();
            assert_eq!(third.await.unwrap().unwrap(), 7);
            release.send(()).unwrap();
            for producer in staying {
                producer.await.unwrap().unwrap();
            }
            assert_eq!(places.available_permits(), 2);
        });
    }

    #[test]
    fn a_stream_id_names_the_request_the_frames_and_the_segments() {
        let root = Oid::from_bytes([1; 20]);
        let (a, b) = (Oid::from_bytes([2; 20]), Oid::from_bytes([3; 20]));
        let segment = |number: u32, frames: u64| hr_store::SegmentInfo {
            number,
            path: "segment".into(),
            frames,
            stored_bytes: 10,
            real_bytes: 20,
            file_bytes: 100 + frames,
        };
        let segments = [segment(1, 4), segment(2, 9)];
        let blob = |byte: u8| ContentId::Blob(Oid::from_bytes([byte; 20]));
        let frames = [blob(7), blob(8), ContentId::Lfs(hr_core::Sha256::from_bytes([9; 32]))];
        let id = stream_id(SegmentMode::Delta, &root, &[a, b], &frames, &segments);
        assert!(id.len() <= hr_proto::MAX_STREAM_ID_BYTES);
        // The same request for the same frames of the same segments is
        // the same stream.
        assert_eq!(id, stream_id(SegmentMode::Delta, &root, &[b, a], &frames, &segments));
        // Another mode, root, have set or segment set is another one.
        assert_ne!(id, stream_id(SegmentMode::Checkpoint, &root, &[a, b], &frames, &segments));
        assert_ne!(id, stream_id(SegmentMode::Delta, &a, &[a, b], &frames, &segments));
        assert_ne!(id, stream_id(SegmentMode::Delta, &root, &[a], &frames, &segments));
        assert_ne!(id, stream_id(SegmentMode::Delta, &root, &[a, b], &frames, &segments[..1]));
        let rewritten = [segment(1, 4), segment(3, 9)];
        assert_ne!(id, stream_id(SegmentMode::Delta, &root, &[a, b], &frames, &rewritten));
        // And so are other frames for the same request: fewer, in
        // another order, or an LFS object in the place of a blob.
        let other =
            |frames: &[ContentId]| stream_id(SegmentMode::Delta, &root, &[a, b], frames, &segments);
        assert_ne!(id, other(&frames[..2]));
        assert_ne!(id, other(&[frames[1], frames[0], frames[2]]));
        assert_ne!(id, other(&[]));
        let as_lfs = ContentId::Lfs(hr_core::Sha256::from_bytes([7; 32]));
        assert_ne!(other(&[blob(7)]), other(&[as_lfs]));
    }

    #[test]
    fn a_call_states_both_versions_or_is_refused() {
        let ours = (Some(hr_proto::PROTOCOL_VERSION), Some(hr_store::FORMAT_VERSION));
        assert!(check_versions(&metadata(ours.0, ours.1)).is_ok());
        for (protocol, format) in [
            (None, None),
            (ours.0, None),
            (None, ours.1),
            (ours.0, Some(hr_store::FORMAT_VERSION + 1)),
            (Some(hr_proto::PROTOCOL_VERSION + 1), ours.1),
        ] {
            let refused = check_versions(&metadata(protocol, format)).unwrap_err();
            assert_eq!(refused.code(), Code::FailedPrecondition);
            assert_eq!(
                refused.metadata().get(hr_proto::META_REFUSED).unwrap(),
                hr_proto::REFUSED_VERSION
            );
        }
    }
}
