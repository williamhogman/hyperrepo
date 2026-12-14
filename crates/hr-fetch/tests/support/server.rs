//! A loopback gRPC server over any `Upstream`: the server half of the
//! protocol, as far as the transport tests of this crate need it.
//!
//! It serves the six calls from a `FakeUpstream` (or a wrapper of one),
//! so that every fault the fake injects can also be injected over a real
//! HTTP/2 connection. It checks the version metadata of every call and
//! refuses a call without it, as hyperrepo-server must, and it keeps a
//! log of the calls and of the `GetBlobs` streams it saw. A few
//! switches make it break the schema on purpose.
//!
//! It is not hyperrepo-server: that crate may not depend on this one,
//! nor this one on it (the walls). The loopback suite against the real
//! server belongs to the integration stage.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hr_core::Oid;
use hr_fetch::upstream::{
    DeltaRequest, Flow, FrameSink, IngestState, RefQuery, Rejected, SegmentCursor, SegmentMode,
    TreeSink,
};
use hr_fetch::{Upstream, UpstreamError};
use hr_proto::v1;
use hr_proto::v1::hyperrepo_server::{Hyperrepo, HyperrepoServer};
use tokio::sync::mpsc;
use tonic::codegen::tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::metadata::MetadataValue;
use tonic::{Request, Response, Status, Streaming};

/// What the server saw.
#[derive(Debug, Default)]
pub(crate) struct ServerLog {
    /// Every call, by method name, with whether its version metadata
    /// was right.
    calls: Mutex<Vec<(&'static str, bool)>>,
    /// `GetBlobs` streams opened so far.
    pub(crate) blob_streams_opened: AtomicUsize,
    /// `GetBlobs` streams open now.
    pub(crate) blob_streams_live: AtomicUsize,
    /// The most that were open at once.
    pub(crate) blob_streams_peak: AtomicUsize,
}

impl ServerLog {
    pub(crate) fn calls(&self) -> Vec<(&'static str, bool)> {
        self.calls.lock().unwrap().clone()
    }
}

/// Ways to break the schema on purpose.
#[derive(Debug, Default)]
pub(crate) struct Mischief {
    /// Start every tree stream with a chunk that has no part.
    pub(crate) partless_tree_chunk: AtomicBool,
    /// End every tree stream without its final message.
    pub(crate) no_trees_done: AtomicBool,
    /// Answer every resolve item with an ingest state no build knows.
    pub(crate) unknown_ingest_state: AtomicBool,
    /// Answer every lease with a state no build knows.
    pub(crate) unknown_lease_state: AtomicBool,
    /// Close a `GetBlobs` stream after each batch it answered.
    pub(crate) one_batch_per_stream: AtomicBool,
}

struct Service {
    upstream: Arc<dyn Upstream>,
    log: Arc<ServerLog>,
    mischief: Arc<Mischief>,
}

fn refusal(message: &str, reason: &'static str) -> Status {
    let mut status = Status::failed_precondition(message);
    status.metadata_mut().insert(hr_proto::META_REFUSED, MetadataValue::from_static(reason));
    status
}

fn status_of(error: &UpstreamError) -> Status {
    match error {
        UpstreamError::Version(message) => refusal(message, hr_proto::REFUSED_VERSION),
        UpstreamError::StreamChanged => refusal("the stream changed", hr_proto::REFUSED_STREAM),
        UpstreamError::Unavailable(message) => Status::unavailable(message),
        UpstreamError::Timeout(_) => Status::deadline_exceeded("the fake timed out"),
        UpstreamError::Malformed(message) => Status::invalid_argument(message),
        other => Status::not_found(other.to_string()),
    }
}

fn invalid(error: impl std::fmt::Display) -> Status {
    Status::invalid_argument(error.to_string())
}

impl Service {
    /// The check every method starts with: the client must state the
    /// protocol version and the store format this server speaks.
    fn enter<T>(&self, method: &'static str, request: &Request<T>) -> Result<(), Status> {
        let stated = |key: &str, expected: u32| {
            request.metadata().get(key).and_then(|value| value.to_str().ok())
                == Some(expected.to_string().as_str())
        };
        let right = stated(hr_proto::META_PROTOCOL_VERSION, hr_proto::PROTOCOL_VERSION)
            && stated(hr_proto::META_ACCEPT_STORE_FORMAT, hr_store::FORMAT_VERSION);
        self.log.calls.lock().unwrap().push((method, right));
        if right {
            Ok(())
        } else {
            Err(refusal(
                "the call does not state versions this server speaks",
                hr_proto::REFUSED_VERSION,
            ))
        }
    }
}

type Stream<T> = ReceiverStream<Result<T, Status>>;

/// Sends tree records in chunks and aux frames as they come.
struct TreeChunks {
    out: mpsc::Sender<Result<v1::TreeChunk, Status>>,
    records: Vec<Vec<u8>>,
    bytes: usize,
}

impl TreeChunks {
    fn send(&mut self, part: v1::tree_chunk::Part) -> Result<(), Rejected> {
        self.out
            .blocking_send(Ok(v1::TreeChunk { part: Some(part) }))
            .map_err(|_| Rejected("the client went away".to_owned()))
    }

    fn flush(&mut self) -> Result<(), Rejected> {
        if self.records.is_empty() {
            return Ok(());
        }
        self.bytes = 0;
        let records = self.records.drain(..).map(Into::into).collect();
        self.send(v1::tree_chunk::Part::Trees(v1::TreeRecords { records }))
    }
}

impl TreeSink for TreeChunks {
    fn record(&mut self, record: &[u8]) -> Result<(), Rejected> {
        self.records.push(record.to_vec());
        self.bytes += record.len();
        // Small chunks, so that a stream of a small fixture has several.
        if self.bytes >= 512 { self.flush() } else { Ok(()) }
    }

    fn aux_frames(&mut self, piece: &[u8]) -> Result<(), Rejected> {
        self.flush()?;
        self.send(v1::tree_chunk::Part::AuxFrames(piece.to_vec().into()))
    }
}

/// Keeps the pieces of a frame stream.
#[derive(Default)]
struct Pieces(Vec<Vec<u8>>);

impl FrameSink for Pieces {
    fn frames(&mut self, piece: &[u8]) -> Result<(), Rejected> {
        self.0.push(piece.to_vec());
        Ok(())
    }
}

fn delta_request(
    root_tree: &[u8],
    have_roots: &[u8],
    commit: &[u8],
) -> Result<DeltaRequest, Status> {
    Ok(DeltaRequest {
        root_tree: hr_proto::oid("root_tree", root_tree).map_err(invalid)?,
        have_roots: hr_proto::have_roots(have_roots).map_err(invalid)?,
        commit: hr_proto::optional_oid("commit", commit).map_err(invalid)?,
    })
}

fn bytes_of(oid: Option<Oid>) -> Vec<u8> {
    oid.map(|oid| oid.as_bytes().to_vec()).unwrap_or_default()
}

#[tonic::async_trait]
impl Hyperrepo for Service {
    async fn resolve_ref(
        &self,
        request: Request<v1::ResolveRefRequest>,
    ) -> Result<Response<v1::ResolveRefResponse>, Status> {
        self.enter("ResolveRef", &request)?;
        let request = request.into_inner();
        let query = RefQuery {
            refs: request.refs,
            commits: hr_proto::oids("commits", &request.commits).map_err(invalid)?,
            ingest: request.ingest,
        };
        let upstream = self.upstream.clone();
        let resolution = tokio::task::spawn_blocking(move || upstream.resolve(&query))
            .await
            .map_err(invalid)?
            .map_err(|error| status_of(&error))?;
        let unknown = self.mischief.unknown_ingest_state.load(Ordering::Relaxed);
        let items = resolution
            .items
            .into_iter()
            .map(|item| v1::Resolved {
                r#ref: item.name.unwrap_or_default(),
                commit: bytes_of(item.commit).into(),
                root_tree: bytes_of(item.root_tree).into(),
                state: match item.state {
                    _ if unknown => 99,
                    IngestState::Ingested => v1::IngestState::Ingested as i32,
                    IngestState::Pending => v1::IngestState::Pending as i32,
                    IngestState::Unknown => v1::IngestState::Unknown as i32,
                    IngestState::Refused => v1::IngestState::Refused as i32,
                },
                refusal: item.refusal,
            })
            .collect();
        Ok(Response::new(v1::ResolveRefResponse {
            server: Some(v1::ServerInfo {
                protocol_version: resolution.server.protocol_version,
                store_format_version: resolution.server.store_format_version,
                mirror_url: resolution.server.mirror_url,
                server_version: resolution.server.server_version,
            }),
            items,
        }))
    }

    type WatchRefsStream = Stream<v1::RefEvent>;

    async fn watch_refs(
        &self,
        request: Request<v1::WatchRefsRequest>,
    ) -> Result<Response<Self::WatchRefsStream>, Status> {
        self.enter("WatchRefs", &request)?;
        let request = request.into_inner();
        let (out, stream) = mpsc::channel(16);
        let upstream = self.upstream.clone();
        tokio::task::spawn_blocking(move || {
            let watched = upstream.watch_refs(&request.patterns, request.cursor, &mut |event| {
                let message = v1::RefEvent {
                    cursor: event.cursor,
                    r#ref: event.name.unwrap_or_default(),
                    old_commit: bytes_of(event.old_commit).into(),
                    new_commit: bytes_of(event.new_commit).into(),
                    root_tree: bytes_of(event.root_tree).into(),
                    ingested_unix_ms: event.ingested_unix_ms,
                    reset: event.reset,
                };
                // A client that went away ends the watch at its next
                // event or heartbeat.
                if out.blocking_send(Ok(message)).is_ok() { Flow::Continue } else { Flow::Stop }
            });
            if let Err(error) = watched {
                let _ = out.blocking_send(Err(status_of(&error)));
            }
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    type GetTreesStream = Stream<v1::TreeChunk>;

    async fn get_trees(
        &self,
        request: Request<v1::GetTreesRequest>,
    ) -> Result<Response<Self::GetTreesStream>, Status> {
        self.enter("GetTrees", &request)?;
        let request = request.into_inner();
        let delta = delta_request(&request.root_tree, &request.have_roots, &request.commit)?;
        let (out, stream) = mpsc::channel(16);
        let upstream = self.upstream.clone();
        let partless = self.mischief.partless_tree_chunk.load(Ordering::Relaxed);
        let no_done = self.mischief.no_trees_done.load(Ordering::Relaxed);
        tokio::task::spawn_blocking(move || {
            if partless {
                let _ = out.blocking_send(Ok(v1::TreeChunk { part: None }));
            }
            let mut chunks = TreeChunks { out, records: Vec::new(), bytes: 0 };
            let done = upstream.get_trees(&delta, &mut chunks);
            let last = match done {
                Ok(done) if chunks.flush().is_ok() && !no_done => Ok(v1::TreeChunk {
                    part: Some(v1::tree_chunk::Part::Done(v1::TreesDone {
                        records: done.records,
                        aux_blobs: done.aux_blobs,
                    })),
                }),
                Ok(_) => return,
                // What was sent before the failure was sent: a cut
                // stream delivers its first part.
                Err(error) => {
                    let _ = chunks.flush();
                    Err(status_of(&error))
                }
            };
            let _ = chunks.out.blocking_send(last);
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    type GetBlobsStream = Stream<v1::BlobChunk>;

    async fn get_blobs(
        &self,
        request: Request<Streaming<v1::BlobBatch>>,
    ) -> Result<Response<Self::GetBlobsStream>, Status> {
        self.enter("GetBlobs", &request)?;
        let mut batches = request.into_inner();
        let (out, stream) = mpsc::channel(16);
        let upstream = self.upstream.clone();
        let log = self.log.clone();
        let one_batch = self.mischief.one_batch_per_stream.load(Ordering::Relaxed);
        log.blob_streams_opened.fetch_add(1, Ordering::Relaxed);
        let live = log.blob_streams_live.fetch_add(1, Ordering::Relaxed) + 1;
        log.blob_streams_peak.fetch_max(live, Ordering::Relaxed);
        tokio::spawn(async move {
            while let Ok(Some(batch)) = batches.message().await {
                let answer = match hr_proto::content_ids(&batch.blob_oids, &batch.lfs_ids) {
                    Ok(ids) => {
                        let upstream = upstream.clone();
                        tokio::task::spawn_blocking(move || {
                            let mut pieces = Pieces::default();
                            let done = upstream.get_blobs(&ids, &mut pieces);
                            (pieces.0, done)
                        })
                        .await
                        .map_err(invalid)
                    }
                    Err(error) => Err(invalid(error)),
                };
                let (pieces, done) = match answer {
                    Ok(answer) => answer,
                    Err(status) => {
                        let _ = out.send(Err(status)).await;
                        break;
                    }
                };
                let chunk = |frames: Vec<u8>, last: bool| v1::BlobChunk {
                    batch_id: batch.batch_id,
                    frames: frames.into(),
                    missing_blob_oids: Vec::new().into(),
                    missing_lfs_ids: Vec::new().into(),
                    last,
                };
                let mut gone = false;
                for piece in pieces {
                    gone |= out.send(Ok(chunk(piece, false))).await.is_err();
                }
                let last = match done {
                    Ok(done) => {
                        let (blob_oids, lfs_ids) = hr_proto::pack_content_ids(&done.missing);
                        Ok(v1::BlobChunk {
                            missing_blob_oids: blob_oids.into(),
                            missing_lfs_ids: lfs_ids.into(),
                            ..chunk(Vec::new(), true)
                        })
                    }
                    Err(error) => Err(status_of(&error)),
                };
                let failed = last.is_err();
                gone |= out.send(last).await.is_err();
                if gone || failed || one_batch {
                    break;
                }
            }
            log.blob_streams_live.fetch_sub(1, Ordering::Relaxed);
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    type GetSegmentsStream = Stream<v1::SegmentChunk>;

    async fn get_segments(
        &self,
        request: Request<v1::GetSegmentsRequest>,
    ) -> Result<Response<Self::GetSegmentsStream>, Status> {
        self.enter("GetSegments", &request)?;
        let request = request.into_inner();
        let delta = delta_request(&request.root_tree, &request.have_roots, &[])?;
        let mode = match v1::SegmentMode::try_from(request.mode) {
            Ok(v1::SegmentMode::Delta) => SegmentMode::Delta,
            Ok(v1::SegmentMode::Checkpoint) => SegmentMode::Checkpoint,
            _ => return Err(invalid("a segment mode this server does not know")),
        };
        let upstream = self.upstream.clone();
        let mut cursor =
            SegmentCursor { stream_id: request.stream_id.to_vec(), offset: request.offset };
        // The fake names the stream on the cursor, which a sink cannot
        // see: the pieces are kept and sent once the call has ended.
        let (pieces, cursor, done) = tokio::task::spawn_blocking(move || {
            let mut pieces = Pieces::default();
            let done = upstream.get_segments(&delta, mode, &mut cursor, &mut pieces);
            (pieces.0, cursor, done)
        })
        .await
        .map_err(invalid)?;
        // A refusal comes before any message.
        if let Err(error @ (UpstreamError::StreamChanged | UpstreamError::Version(_))) = &done {
            return Err(status_of(error));
        }
        let (out, stream) = mpsc::channel(16);
        tokio::spawn(async move {
            let part = |part| Ok(v1::SegmentChunk { part: Some(part) });
            let begin = v1::SegmentsBegin { stream_id: cursor.stream_id.into() };
            let mut gone = out.send(part(v1::segment_chunk::Part::Begin(begin))).await.is_err();
            for piece in pieces {
                gone |=
                    out.send(part(v1::segment_chunk::Part::Frames(piece.into()))).await.is_err();
            }
            let last = match done {
                Ok(done) => part(v1::segment_chunk::Part::Done(v1::SegmentsDone {
                    frames: done.frames,
                    bytes: done.bytes,
                })),
                Err(error) => Err(status_of(&error)),
            };
            if !gone {
                let _ = out.send(last).await;
            }
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    async fn lease(
        &self,
        request: Request<v1::LeaseRequest>,
    ) -> Result<Response<v1::LeaseResponse>, Status> {
        self.enter("Lease", &request)?;
        let request = request.into_inner();
        let commits = hr_proto::oids("commits", &request.commits).map_err(invalid)?;
        let duration = Duration::from_secs(request.duration_secs);
        let upstream = self.upstream.clone();
        let grants = tokio::task::spawn_blocking(move || upstream.lease(&commits, duration))
            .await
            .map_err(invalid)?
            .map_err(|error| status_of(&error))?;
        let unknown = self.mischief.unknown_lease_state.load(Ordering::Relaxed);
        let grants = grants
            .into_iter()
            .map(|grant| v1::LeaseGrant {
                commit: grant.commit.as_bytes().to_vec().into(),
                state: match grant.kept_until_unix_secs {
                    _ if unknown => 99,
                    Some(_) => v1::LeaseState::Granted as i32,
                    None => v1::LeaseState::UnknownCommit as i32,
                },
                kept_until_unix_secs: grant.kept_until_unix_secs.unwrap_or(0),
            })
            .collect();
        Ok(Response::new(v1::LeaseResponse { grants }))
    }
}

/// The server, listening on a loopback port until it is dropped.
pub(crate) struct TestServer {
    pub(crate) log: Arc<ServerLog>,
    pub(crate) mischief: Arc<Mischief>,
    address: SocketAddr,
    runtime: Option<tokio::runtime::Runtime>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl TestServer {
    /// Serve `upstream` on a free loopback port.
    pub(crate) fn start(upstream: Arc<dyn Upstream>) -> TestServer {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("hr-fetch-test-server")
            .enable_all()
            .build()
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let log = Arc::new(ServerLog::default());
        let mischief = Arc::new(Mischief::default());
        let service = HyperrepoServer::new(Service {
            upstream,
            log: log.clone(),
            mischief: mischief.clone(),
        })
        .max_decoding_message_size(hr_proto::MAX_MESSAGE_BYTES)
        .max_encoding_message_size(hr_proto::MAX_MESSAGE_BYTES);
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let incoming = {
            let _guard = runtime.enter();
            TcpListenerStream::new(tokio::net::TcpListener::from_std(listener).unwrap())
        };
        runtime.spawn(async move {
            let served = tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming_shutdown(incoming, async {
                    let _ = stopped.await;
                })
                .await;
            served.unwrap();
        });
        TestServer { log, mischief, address, runtime: Some(runtime), stop: Some(stop) }
    }

    /// The endpoint a client connects to.
    pub(crate) fn endpoint(&self) -> String {
        format!("http://{}", self.address)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        // Blocking tasks of calls a test left open (a watch between two
        // heartbeats) must not keep the test process alive.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}
