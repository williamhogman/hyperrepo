//! The tonic transport.
//!
//! [`GrpcUpstream`] owns a small tokio runtime and one HTTP/2 channel.
//! Every [`Upstream`] method blocks the calling thread on that runtime, so
//! no caller is async. The channel is lazy: constructing the upstream
//! makes no connection, and a server that is down shows as
//! `UpstreamError::Unavailable` on the first call.
//!
//! Stream handling:
//!
//! - at most `hr_proto::MAX_BLOB_STREAMS` `GetBlobs` streams, opened on
//!   demand and reused; a batch waits for a free stream, never opens a
//!   fifth. A stream carries one batch at a time, so the chunks of a
//!   batch never mix with another's. A reused stream that turns out to
//!   be dead before it answered is replaced once, so that a server
//!   restart between two reads is not a read error;
//! - HTTP/2 windows and message limits from `hr-proto`;
//! - a call's bound is `call_timeout_ms` for unary calls and an idle
//!   bound of the same length for a stream: the time since the last
//!   message that carried something. A message that carries nothing (a
//!   chunk with no record, or with no frame byte) is no sign of life
//!   and gives the stream no more time. A stream also ends when the
//!   deadline of its sink passes, whatever the server sends or does
//!   not send meanwhile;
//! - every call carries the metadata `hr_proto::META_PROTOCOL_VERSION`
//!   and `hr_proto::META_ACCEPT_STORE_FORMAT` (this build's
//!   `hr_store::FORMAT_VERSION`); a `FAILED_PRECONDITION` whose trailer
//!   `hr_proto::META_REFUSED` says `version` is `UpstreamError::Version`,
//!   and one that says `stream` is `UpstreamError::StreamChanged`;
//! - an enum value this build does not know is read as unspecified and
//!   fails its item (an unknown ingest state is refused, an unknown
//!   lease state is no grant), and a stream message with no known part
//!   ends the call as `Malformed`;
//! - a stream that ends without its final message is `Unavailable`:
//!   nothing it carried may be taken for complete.

use std::future::Future;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hr_api::config::ServerEndpoint;
use hr_core::{ContentId, Oid};
use hr_proto::v1;
use hr_proto::v1::hyperrepo_client::HyperrepoClient;
use tokio::sync::mpsc;
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status, Streaming};

use crate::upstream::{
    BlobsDone, DeltaRequest, Flow, FrameSink, IngestState, LeaseGrant, RefEvent, RefQuery,
    Resolution, Resolved, SegmentCursor, SegmentMode, SegmentsDone, ServerInfo, TreeSink,
    TreesDone, Upstream, UpstreamError,
};

/// One open `GetBlobs` stream: where batches go in and chunks come out.
struct BlobStream {
    batches: mpsc::Sender<v1::BlobBatch>,
    chunks: Streaming<v1::BlobChunk>,
}

/// The `GetBlobs` streams of one upstream.
#[derive(Default)]
struct StreamPool {
    idle: Vec<BlobStream>,
    /// Streams that exist: idle ones and those a batch is using.
    open: usize,
    next_batch: u64,
}

impl std::fmt::Debug for StreamPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamPool")
            .field("idle", &self.idle.len())
            .field("open", &self.open)
            .finish_non_exhaustive()
    }
}

/// The server over gRPC.
#[derive(Debug)]
pub struct GrpcUpstream {
    runtime: tokio::runtime::Runtime,
    client: HyperrepoClient<Channel>,
    repository: String,
    node: String,
    call_timeout: Duration,
    protocol_version: MetadataValue<Ascii>,
    store_format: MetadataValue<Ascii>,
    streams: Mutex<StreamPool>,
    /// Signalled when a `GetBlobs` stream becomes free or is closed.
    stream_freed: Condvar,
}

fn malformed(error: impl std::fmt::Display) -> UpstreamError {
    UpstreamError::Malformed(error.to_string())
}

fn cut_short(what: &str) -> UpstreamError {
    UpstreamError::Unavailable(format!("the {what} stream ended without its final message"))
}

impl GrpcUpstream {
    /// An upstream for one repository on one server. Makes no connection.
    pub fn new(endpoint: &ServerEndpoint, repository: &str) -> Result<GrpcUpstream, UpstreamError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("hr-fetch-io")
            .enable_time()
            .enable_io()
            .build()
            .map_err(|error| {
                UpstreamError::Unavailable(format!("start the I/O runtime: {error}"))
            })?;
        let target = Endpoint::from_shared(endpoint.endpoint.clone())
            .map_err(|error| UpstreamError::Malformed(format!("server endpoint: {error}")))?
            .connect_timeout(Duration::from_millis(endpoint.connect_timeout_ms))
            .initial_stream_window_size(hr_proto::H2_STREAM_WINDOW)
            .initial_connection_window_size(hr_proto::H2_CONNECTION_WINDOW);
        // `connect_lazy` registers with the runtime's reactor.
        let channel = {
            let _guard = runtime.enter();
            target.connect_lazy()
        };
        let client = HyperrepoClient::new(channel)
            .max_decoding_message_size(hr_proto::MAX_MESSAGE_BYTES)
            .max_encoding_message_size(hr_proto::MAX_MESSAGE_BYTES);
        let decimal = |number: u32| number.to_string().parse::<MetadataValue<Ascii>>();
        Ok(GrpcUpstream {
            runtime,
            client,
            repository: repository.to_owned(),
            node: String::new(),
            call_timeout: Duration::from_millis(endpoint.call_timeout_ms),
            protocol_version: decimal(hr_proto::PROTOCOL_VERSION).map_err(malformed)?,
            store_format: decimal(hr_store::FORMAT_VERSION).map_err(malformed)?,
            streams: Mutex::default(),
            stream_freed: Condvar::new(),
        })
    }

    /// The same upstream, naming this node in its `Lease` calls.
    #[must_use]
    pub fn with_node(mut self, node: &str) -> GrpcUpstream {
        node.clone_into(&mut self.node);
        self
    }

    /// `GetBlobs` streams this upstream holds open, idle or in use.
    #[must_use]
    pub fn open_blob_streams(&self) -> usize {
        self.pool().open
    }

    fn pool(&self) -> MutexGuard<'_, StreamPool> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A request with the version metadata every call carries.
    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        let metadata = request.metadata_mut();
        metadata.insert(hr_proto::META_PROTOCOL_VERSION, self.protocol_version.clone());
        metadata.insert(hr_proto::META_ACCEPT_STORE_FORMAT, self.store_format.clone());
        request
    }

    /// What a failure status means to the caller.
    fn failure(&self, status: &Status) -> UpstreamError {
        let refused =
            status.metadata().get(hr_proto::META_REFUSED).and_then(|value| value.to_str().ok());
        match (status.code(), refused) {
            (Code::FailedPrecondition, Some(hr_proto::REFUSED_VERSION)) => {
                UpstreamError::Version(status.message().to_owned())
            }
            (Code::FailedPrecondition, Some(hr_proto::REFUSED_STREAM)) => {
                UpstreamError::StreamChanged
            }
            (Code::DeadlineExceeded, _) => UpstreamError::Timeout(self.call_timeout),
            // A connection that could not be made or broke.
            (Code::Unavailable | Code::Unknown | Code::Cancelled | Code::Aborted, _) => {
                UpstreamError::Unavailable(format!("{:?}: {}", status.code(), status.message()))
            }
            (code, _) => UpstreamError::Status(format!("{code:?}: {}", status.message())),
        }
    }

    /// One step of a call, within the call bound: the answer of a unary
    /// call or the headers of a stream.
    async fn bounded<T>(
        &self,
        step: impl Future<Output = Result<T, Status>>,
    ) -> Result<T, UpstreamError> {
        self.bounded_until(self.patience(None), step).await
    }

    /// When a stream stops being waited for, counted from now: the call
    /// bound, or the deadline of the stream's sink when that is sooner.
    /// A stream call takes it anew after every message that carried
    /// something, and only then.
    fn patience(&self, deadline: Option<Instant>) -> Instant {
        let idle = Instant::now() + self.call_timeout;
        deadline.map_or(idle, |deadline| deadline.min(idle))
    }

    /// One step of a call that must end by `until`: a step that would
    /// begin after it is not taken, also when its answer is ready.
    async fn bounded_until<T>(
        &self,
        until: Instant,
        step: impl Future<Output = Result<T, Status>>,
    ) -> Result<T, UpstreamError> {
        let timed_out = || UpstreamError::Timeout(self.call_timeout);
        let left = until.checked_duration_since(Instant::now()).filter(|left| !left.is_zero());
        match tokio::time::timeout(left.ok_or_else(timed_out)?, step).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(status)) => Err(self.failure(&status)),
            Err(_) => Err(timed_out()),
        }
    }

    /// A free `GetBlobs` stream, or `None` with leave to open one. Waits
    /// while all four are in use.
    fn take_stream(&self) -> Result<Option<BlobStream>, UpstreamError> {
        let deadline = Instant::now() + self.call_timeout;
        let mut pool = self.pool();
        loop {
            if let Some(stream) = pool.idle.pop() {
                return Ok(Some(stream));
            }
            if pool.open < hr_proto::MAX_BLOB_STREAMS {
                pool.open += 1;
                return Ok(None);
            }
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or(UpstreamError::Timeout(self.call_timeout))?;
            pool = self
                .stream_freed
                .wait_timeout(pool, left)
                .map_or_else(|poisoned| poisoned.into_inner().0, |(pool, _)| pool);
        }
    }

    /// Gives a stream back after a batch, or closes it after a failure.
    fn return_stream(&self, stream: Option<BlobStream>) {
        let mut pool = self.pool();
        match stream {
            Some(stream) => pool.idle.push(stream),
            None => pool.open -= 1,
        }
        drop(pool);
        self.stream_freed.notify_one();
    }

    /// Sends one batch on a stream, a new one when `stream` is `None`,
    /// and reads its chunks into the sink. Returns the stream for reuse
    /// with the answer. `answered` is set once a chunk arrived.
    async fn batch_on(
        &self,
        stream: Option<BlobStream>,
        batch_id: u64,
        ids: &[ContentId],
        sink: &mut dyn FrameSink,
        answered: &mut bool,
    ) -> Result<(BlobStream, BlobsDone), UpstreamError> {
        let (blob_oids, lfs_ids) = hr_proto::pack_content_ids(ids);
        let mut batch = v1::BlobBatch {
            repository: String::new(),
            batch_id,
            blob_oids: blob_oids.into(),
            lfs_ids: lfs_ids.into(),
        };
        let gone = || UpstreamError::Unavailable("the blob stream is closed".to_owned());
        let mut stream = match stream {
            Some(stream) => {
                let sent = tokio::time::timeout(self.call_timeout, stream.batches.send(batch));
                match sent.await {
                    Ok(Ok(())) => stream,
                    Ok(Err(_)) => return Err(gone()),
                    Err(_) => return Err(UpstreamError::Timeout(self.call_timeout)),
                }
            }
            None => {
                // The first message names the repository. It is queued
                // before the call, so that a server which reads a
                // message before it answers finds one.
                batch.repository.clone_from(&self.repository);
                let (batches, queue) = mpsc::channel(1);
                batches.send(batch).await.map_err(|_| gone())?;
                let mut client = self.client.clone();
                let request = self.request(ReceiverStream::new(queue));
                let chunks = self.bounded(client.get_blobs(request)).await?.into_inner();
                BlobStream { batches, chunks }
            }
        };
        let mut until = self.patience(sink.deadline());
        loop {
            let chunk = self
                .bounded_until(until, stream.chunks.message())
                .await?
                .ok_or_else(|| cut_short("blob"))?;
            *answered = true;
            if chunk.batch_id != batch_id {
                return Err(UpstreamError::Malformed(format!(
                    "a chunk of batch {} arrived while batch {batch_id} was read",
                    chunk.batch_id
                )));
            }
            if !chunk.frames.is_empty() {
                sink.frames(&chunk.frames)?;
                until = self.patience(sink.deadline());
            }
            if chunk.last {
                let missing =
                    hr_proto::content_ids(&chunk.missing_blob_oids, &chunk.missing_lfs_ids)
                        .map_err(malformed)?;
                return Ok((stream, BlobsDone { missing }));
            }
        }
    }

    fn delta_request(&self, request: &DeltaRequest) -> Result<(Vec<u8>, Vec<u8>), UpstreamError> {
        if request.have_roots.len() > hr_proto::MAX_HAVE_ROOTS {
            return Err(UpstreamError::Malformed(format!(
                "{} have roots, the protocol carries at most {}",
                request.have_roots.len(),
                hr_proto::MAX_HAVE_ROOTS
            )));
        }
        let commit = request.commit.map(|commit| commit.as_bytes().to_vec()).unwrap_or_default();
        Ok((hr_proto::pack_oids(&request.have_roots), commit))
    }
}

fn ref_event(event: v1::RefEvent) -> Result<RefEvent, UpstreamError> {
    Ok(RefEvent {
        cursor: event.cursor,
        old_commit: hr_proto::optional_oid("old_commit", &event.old_commit).map_err(malformed)?,
        new_commit: hr_proto::optional_oid("new_commit", &event.new_commit).map_err(malformed)?,
        root_tree: hr_proto::optional_oid("root_tree", &event.root_tree).map_err(malformed)?,
        name: Some(event.r#ref).filter(|name| !name.is_empty()),
        ingested_unix_ms: event.ingested_unix_ms,
        reset: event.reset,
    })
}

fn resolved(item: v1::Resolved) -> Result<Resolved, UpstreamError> {
    // An enum value this build does not know reads as unspecified, and
    // unspecified fails the item: the commit is not mountable.
    let (state, refusal) = match v1::IngestState::try_from(item.state) {
        Ok(v1::IngestState::Ingested) => (IngestState::Ingested, item.refusal),
        Ok(v1::IngestState::Pending) => (IngestState::Pending, item.refusal),
        Ok(v1::IngestState::Unknown) => (IngestState::Unknown, item.refusal),
        Ok(v1::IngestState::Refused) => (IngestState::Refused, item.refusal),
        Ok(v1::IngestState::Unspecified) | Err(_) => (
            IngestState::Refused,
            format!("the server sent ingest state {}, which this build does not know", item.state),
        ),
    };
    Ok(Resolved {
        name: Some(item.r#ref).filter(|name| !name.is_empty()),
        commit: hr_proto::optional_oid("commit", &item.commit).map_err(malformed)?,
        root_tree: hr_proto::optional_oid("root_tree", &item.root_tree).map_err(malformed)?,
        state,
        refusal,
    })
}

impl Upstream for GrpcUpstream {
    fn resolve(&self, query: &RefQuery) -> Result<Resolution, UpstreamError> {
        let request = self.request(v1::ResolveRefRequest {
            repository: self.repository.clone(),
            refs: query.refs.clone(),
            commits: hr_proto::pack_oids(&query.commits).into(),
            ingest: query.ingest,
        });
        let mut client = self.client.clone();
        let response =
            self.runtime.block_on(self.bounded(client.resolve_ref(request)))?.into_inner();
        let server = response
            .server
            .ok_or_else(|| malformed("a resolve response without the server's versions"))?;
        if response.items.len() != query.refs.len() + query.commits.len() {
            return Err(UpstreamError::Malformed(format!(
                "{} items for {} refs and {} commits",
                response.items.len(),
                query.refs.len(),
                query.commits.len()
            )));
        }
        let items: Vec<Resolved> =
            response.items.into_iter().map(resolved).collect::<Result<_, _>>()?;
        // The items of the commits follow those of the refs, in request
        // order. One that names another commit answers another question.
        for (asked, item) in query.commits.iter().zip(&items[query.refs.len()..]) {
            if item.commit != Some(*asked) {
                return Err(malformed(format!(
                    "an item for another commit than {asked}, which was asked about"
                )));
            }
        }
        Ok(Resolution {
            server: ServerInfo {
                protocol_version: server.protocol_version,
                store_format_version: server.store_format_version,
                mirror_url: server.mirror_url,
                server_version: server.server_version,
            },
            items,
        })
    }

    fn watch_refs(
        &self,
        patterns: &[String],
        cursor: u64,
        on_event: &mut dyn FnMut(RefEvent) -> Flow,
    ) -> Result<(), UpstreamError> {
        let request = self.request(v1::WatchRefsRequest {
            repository: self.repository.clone(),
            patterns: patterns.to_vec(),
            cursor,
        });
        let mut client = self.client.clone();
        let mut events =
            self.runtime.block_on(self.bounded(client.watch_refs(request)))?.into_inner();
        loop {
            // A watch has no final message: the server ends it only by
            // failing, and a silent end is a broken stream.
            let event = self
                .runtime
                .block_on(self.bounded(events.message()))?
                .ok_or_else(|| UpstreamError::Unavailable("the ref stream ended".to_owned()))?;
            if on_event(ref_event(event)?) == Flow::Stop {
                return Ok(());
            }
        }
    }

    fn get_trees(
        &self,
        request: &DeltaRequest,
        sink: &mut dyn TreeSink,
    ) -> Result<TreesDone, UpstreamError> {
        let (have_roots, commit) = self.delta_request(request)?;
        let message = self.request(v1::GetTreesRequest {
            repository: self.repository.clone(),
            root_tree: request.root_tree.as_bytes().to_vec().into(),
            have_roots: have_roots.into(),
            commit: commit.into(),
        });
        let mut client = self.client.clone();
        self.runtime.block_on(async {
            let mut until = self.patience(sink.deadline());
            let mut chunks =
                self.bounded_until(until, client.get_trees(message)).await?.into_inner();
            loop {
                let chunk = self
                    .bounded_until(until, chunks.message())
                    .await?
                    .ok_or_else(|| cut_short("tree"))?;
                let carried = match chunk.part {
                    Some(v1::tree_chunk::Part::Trees(trees)) => {
                        for record in &trees.records {
                            sink.record(record)?;
                        }
                        !trees.records.is_empty()
                    }
                    Some(v1::tree_chunk::Part::AuxFrames(frames)) => {
                        sink.aux_frames(&frames)?;
                        !frames.is_empty()
                    }
                    Some(v1::tree_chunk::Part::Done(done)) => {
                        return Ok(TreesDone { records: done.records, aux_blobs: done.aux_blobs });
                    }
                    // A part this build does not know: skipping it could
                    // mark an incomplete root complete.
                    None => return Err(malformed("a tree chunk with no part this build knows")),
                };
                if carried {
                    until = self.patience(sink.deadline());
                }
            }
        })
    }

    fn get_blobs(
        &self,
        ids: &[ContentId],
        sink: &mut dyn FrameSink,
    ) -> Result<BlobsDone, UpstreamError> {
        let batch_id = {
            let mut pool = self.pool();
            pool.next_batch += 1;
            pool.next_batch
        };
        let mut stream = self.take_stream()?;
        loop {
            let reused = stream.is_some();
            let mut answered = false;
            let result = self.runtime.block_on(self.batch_on(
                stream.take(),
                batch_id,
                ids,
                sink,
                &mut answered,
            ));
            match result {
                Ok((stream, done)) => {
                    self.return_stream(Some(stream));
                    return Ok(done);
                }
                // An idle stream can die unseen (a server restart). The
                // batch was not answered: ask again on a fresh stream,
                // which the closed one made room for.
                Err(UpstreamError::Unavailable(_)) if reused && !answered => {}
                Err(error) => {
                    self.return_stream(None);
                    return Err(error);
                }
            }
        }
    }

    fn get_segments(
        &self,
        request: &DeltaRequest,
        mode: SegmentMode,
        cursor: &mut SegmentCursor,
        sink: &mut dyn FrameSink,
    ) -> Result<SegmentsDone, UpstreamError> {
        let (have_roots, _) = self.delta_request(request)?;
        let mode = match mode {
            SegmentMode::Delta => v1::SegmentMode::Delta,
            SegmentMode::Checkpoint => v1::SegmentMode::Checkpoint,
        };
        let message = self.request(v1::GetSegmentsRequest {
            repository: self.repository.clone(),
            root_tree: request.root_tree.as_bytes().to_vec().into(),
            have_roots: have_roots.into(),
            mode: mode.into(),
            offset: cursor.offset,
            stream_id: cursor.stream_id.clone().into(),
        });
        let mut client = self.client.clone();
        self.runtime.block_on(async {
            let mut until = self.patience(sink.deadline());
            let mut chunks =
                self.bounded_until(until, client.get_segments(message)).await?.into_inner();
            let mut begun = false;
            loop {
                let chunk = self
                    .bounded_until(until, chunks.message())
                    .await?
                    .ok_or_else(|| cut_short("segment"))?;
                // The stream's id and a piece with bytes carry
                // something; an empty piece does not.
                let carried = !matches!(
                    &chunk.part,
                    Some(v1::segment_chunk::Part::Frames(frames)) if frames.is_empty()
                );
                if carried {
                    until = self.patience(sink.deadline());
                }
                match chunk.part {
                    Some(v1::segment_chunk::Part::Begin(begin)) if !begun => {
                        if begin.stream_id.is_empty()
                            || begin.stream_id.len() > hr_proto::MAX_STREAM_ID_BYTES
                        {
                            return Err(malformed(
                                "a segment stream id of a length the schema forbids",
                            ));
                        }
                        if cursor.stream_id.is_empty() {
                            cursor.stream_id = begin.stream_id.to_vec();
                        } else if cursor.stream_id != begin.stream_id {
                            // Other bytes than the ones resumed: what is
                            // held of the old stream does not continue.
                            return Err(UpstreamError::StreamChanged);
                        }
                        begun = true;
                    }
                    Some(v1::segment_chunk::Part::Frames(frames)) if begun => {
                        sink.frames(&frames)?;
                        cursor.offset += frames.len() as u64;
                    }
                    Some(v1::segment_chunk::Part::Done(done)) if begun => {
                        return Ok(SegmentsDone { frames: done.frames, bytes: done.bytes });
                    }
                    Some(_) => {
                        return Err(malformed(
                            "a segment stream that does not start with its id, or names it twice",
                        ));
                    }
                    None => return Err(malformed("a segment chunk with no part this build knows")),
                }
            }
        })
    }

    fn lease(&self, commits: &[Oid], duration: Duration) -> Result<Vec<LeaseGrant>, UpstreamError> {
        let request = self.request(v1::LeaseRequest {
            repository: self.repository.clone(),
            node: self.node.clone(),
            commits: hr_proto::pack_oids(commits).into(),
            duration_secs: duration.as_secs(),
        });
        let mut client = self.client.clone();
        let response = self.runtime.block_on(self.bounded(client.lease(request)))?.into_inner();
        if response.grants.len() != commits.len() {
            return Err(UpstreamError::Malformed(format!(
                "{} grants for {} commits",
                response.grants.len(),
                commits.len()
            )));
        }
        commits
            .iter()
            .zip(response.grants)
            .map(|(commit, grant)| {
                if hr_proto::oid("commit", &grant.commit).map_err(malformed)? != *commit {
                    return Err(malformed("a grant for another commit than the one asked for"));
                }
                // Only a state this build knows as granted is a grant.
                let granted = v1::LeaseState::try_from(grant.state) == Ok(v1::LeaseState::Granted);
                Ok(LeaseGrant {
                    commit: *commit,
                    kept_until_unix_secs: granted.then_some(grant.kept_until_unix_secs),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use hr_common::error::{Classify, ErrorKind};

    use super::*;

    #[test]
    fn construction_makes_no_connection_and_refuses_a_bad_endpoint() {
        let endpoint = ServerEndpoint::default();
        let upstream = GrpcUpstream::new(&endpoint, "monorepo").unwrap().with_node("node-1");
        assert_eq!((upstream.repository.as_str(), upstream.node.as_str()), ("monorepo", "node-1"));
        assert_eq!(upstream.call_timeout, Duration::from_secs(10));
        assert_eq!(upstream.open_blob_streams(), 0);
        let bad = ServerEndpoint { endpoint: "not a uri".into(), ..endpoint };
        assert_eq!(GrpcUpstream::new(&bad, "x").unwrap_err().code(), "upstream.malformed");
    }

    #[test]
    fn a_status_is_read_by_its_code_and_its_refusal_trailer() {
        let upstream = GrpcUpstream::new(&ServerEndpoint::default(), "r").unwrap();
        let refusal = |value: &'static str| {
            let mut status = Status::failed_precondition("refused");
            status.metadata_mut().insert(hr_proto::META_REFUSED, MetadataValue::from_static(value));
            status
        };
        let version = upstream.failure(&refusal(hr_proto::REFUSED_VERSION));
        assert_eq!((version.kind(), version.code()), (ErrorKind::Unsupported, "upstream.version"));
        assert_eq!(
            upstream.failure(&refusal(hr_proto::REFUSED_STREAM)),
            UpstreamError::StreamChanged
        );
        // A refusal this build does not know is a refusal, not a version.
        assert_eq!(upstream.failure(&refusal("other")).code(), "upstream.status");
        assert_eq!(
            upstream.failure(&Status::failed_precondition("plain")).code(),
            "upstream.status"
        );
        assert_eq!(upstream.failure(&Status::unavailable("down")).kind(), ErrorKind::Unavailable);
        assert_eq!(
            upstream.failure(&Status::deadline_exceeded("slow")),
            UpstreamError::Timeout(Duration::from_secs(10))
        );
        assert_eq!(upstream.failure(&Status::not_found("x")).code(), "upstream.status");
    }

    #[test]
    fn unknown_enum_values_fail_their_item() {
        let item = |state: i32| v1::Resolved {
            r#ref: String::new(),
            commit: vec![1; 20].into(),
            root_tree: vec![2; 20].into(),
            state,
            refusal: String::new(),
        };
        let known = resolved(item(v1::IngestState::Ingested as i32)).unwrap();
        assert_eq!((known.state, known.name), (IngestState::Ingested, None));
        for state in [0, 99] {
            let unknown = resolved(item(state)).unwrap();
            assert_eq!(unknown.state, IngestState::Refused, "state {state}");
            assert!(unknown.refusal.contains("does not know"));
        }
        let mut short = item(1);
        short.commit = vec![1; 19].into();
        assert_eq!(resolved(short).unwrap_err().code(), "upstream.malformed");
    }
}
