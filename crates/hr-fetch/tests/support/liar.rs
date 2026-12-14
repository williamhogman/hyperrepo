//! A loopback gRPC server that follows a script: what `GrpcUpstream`
//! is sent when a server breaks the rules of a stream.
//!
//! `support/server.rs` serves an `Upstream`, so it can only send what an
//! `Upstream` can say. The rules the transport itself keeps (a chunk of
//! another batch, a stream id of a forbidden length, a resume answered
//! by another stream, a chunk with no part, a wrong item count, an item
//! or a grant for another commit, a stream that goes silent, never ends
//! or sends messages that carry nothing) need a server that says
//! exactly what a test writes down. It checks no version metadata and
//! keeps no stores.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hr_proto::v1;
use hr_proto::v1::hyperrepo_server::{Hyperrepo, HyperrepoServer};
use tokio::sync::mpsc;
use tonic::codegen::tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::{Request, Response, Status, Streaming};

/// One step of a scripted `GetSegments` stream.
pub(crate) enum Seg {
    /// The first message: the stream id.
    Begin(Vec<u8>),
    /// A piece of the frame stream.
    Frames(Vec<u8>),
    /// The same piece again and again for this long.
    Repeat(Vec<u8>, Duration),
    /// A chunk with no part.
    Partless,
    /// The final message: frames and bytes.
    Done(u64, u64),
    /// An `UNAVAILABLE` status.
    Fail,
    /// Nothing for this long.
    Silence(Duration),
}

/// What the server says. A test fills it before the call.
#[derive(Default)]
pub(crate) struct Script {
    /// One list of steps per `GetSegments` call, in order.
    pub(crate) segments: Mutex<VecDeque<Vec<Seg>>>,
    /// The stream id and offset of every `GetSegments` request.
    pub(crate) segment_requests: Mutex<Vec<(Vec<u8>, u64)>>,
    /// `GetTrees`: the records of the one tree chunk.
    pub(crate) tree_records: Mutex<Vec<Vec<u8>>>,
    /// `GetTrees`: the aux piece that follows the records, sent again
    /// and again for `aux_for`, and how many times it was sent.
    pub(crate) aux_frame: Mutex<Vec<u8>>,
    pub(crate) aux_for: Mutex<Duration>,
    pub(crate) aux_sent: AtomicU64,
    /// `GetTrees`: after the records and the aux pieces, tree chunks
    /// with no record for this long, one a millisecond.
    pub(crate) empty_trees_for: Mutex<Duration>,
    /// `GetTrees`: then nothing for this long, before the final message.
    pub(crate) tree_silence: Mutex<Duration>,
    /// `GetBlobs`: before the answer of a batch, chunks that carry
    /// nothing and are not the last for this long, one a millisecond.
    pub(crate) empty_blob_chunks_for: Mutex<Duration>,
    /// `GetBlobs`: the batches received.
    pub(crate) blob_batches: AtomicU64,
    /// `GetBlobs`: added to the batch id of every answer.
    pub(crate) batch_id_shift: AtomicU64,
    /// `GetBlobs`: the frame bytes of every answer.
    pub(crate) blob_frames: Mutex<Vec<u8>>,
    /// `ResolveRef`: the number of items in every answer.
    pub(crate) resolve_items: AtomicUsize,
    /// `ResolveRef`: name another commit than the one asked about.
    pub(crate) resolve_other_commit: AtomicBool,
}

struct Liar {
    script: Arc<Script>,
}

type Stream<T> = ReceiverStream<Result<T, Status>>;

fn segment_chunk(part: v1::segment_chunk::Part) -> Result<v1::SegmentChunk, Status> {
    Ok(v1::SegmentChunk { part: Some(part) })
}

#[tonic::async_trait]
impl Hyperrepo for Liar {
    async fn resolve_ref(
        &self,
        request: Request<v1::ResolveRefRequest>,
    ) -> Result<Response<v1::ResolveRefResponse>, Status> {
        let request = request.into_inner();
        let mut commit = request.commits.get(..20).map_or_else(|| vec![1u8; 20], <[u8]>::to_vec);
        if self.script.resolve_other_commit.load(Ordering::Relaxed) {
            commit[0] ^= 0xff;
        }
        let count = self.script.resolve_items.load(Ordering::Relaxed);
        let items = (0..count)
            .map(|_| v1::Resolved {
                r#ref: String::new(),
                commit: commit.clone().into(),
                root_tree: vec![2u8; 20].into(),
                state: v1::IngestState::Ingested as i32,
                refusal: String::new(),
            })
            .collect();
        Ok(Response::new(v1::ResolveRefResponse {
            server: Some(v1::ServerInfo {
                protocol_version: hr_proto::PROTOCOL_VERSION,
                store_format_version: hr_store::FORMAT_VERSION,
                mirror_url: String::new(),
                server_version: "liar".to_owned(),
            }),
            items,
        }))
    }

    type WatchRefsStream = Stream<v1::RefEvent>;

    async fn watch_refs(
        &self,
        _request: Request<v1::WatchRefsRequest>,
    ) -> Result<Response<Self::WatchRefsStream>, Status> {
        // A watch that is accepted and never says anything: no event
        // and no heartbeat. The sender lives as long as the call.
        let (out, stream) = mpsc::channel::<Result<v1::RefEvent, Status>>(1);
        tokio::spawn(async move { out.closed().await });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    type GetTreesStream = Stream<v1::TreeChunk>;

    async fn get_trees(
        &self,
        _request: Request<v1::GetTreesRequest>,
    ) -> Result<Response<Self::GetTreesStream>, Status> {
        let (out, stream) = mpsc::channel::<Result<v1::TreeChunk, Status>>(16);
        let script = self.script.clone();
        tokio::spawn(async move {
            let records = script.tree_records.lock().unwrap().clone();
            let count = records.len() as u64;
            let aux = script.aux_frame.lock().unwrap().clone();
            let aux_for = *script.aux_for.lock().unwrap();
            let records = records.into_iter().map(Into::into).collect();
            let first = v1::TreeChunk {
                part: Some(v1::tree_chunk::Part::Trees(v1::TreeRecords { records })),
            };
            if out.send(Ok(first)).await.is_err() {
                return;
            }
            let started = Instant::now();
            let mut aux_blobs = 0;
            while started.elapsed() < aux_for {
                let part = v1::tree_chunk::Part::AuxFrames(aux.clone().into());
                if out.send(Ok(v1::TreeChunk { part: Some(part) })).await.is_err() {
                    return;
                }
                aux_blobs += 1;
                script.aux_sent.fetch_add(1, Ordering::Relaxed);
            }
            let empty_for = *script.empty_trees_for.lock().unwrap();
            let started = Instant::now();
            while started.elapsed() < empty_for {
                let part = v1::tree_chunk::Part::Trees(v1::TreeRecords { records: Vec::new() });
                if out.send(Ok(v1::TreeChunk { part: Some(part) })).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let silence = *script.tree_silence.lock().unwrap();
            if !silence.is_zero() {
                tokio::time::sleep(silence).await;
            }
            let done = v1::TreesDone { records: count, aux_blobs };
            let part = v1::tree_chunk::Part::Done(done);
            let _ = out.send(Ok(v1::TreeChunk { part: Some(part) })).await;
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    type GetBlobsStream = Stream<v1::BlobChunk>;

    async fn get_blobs(
        &self,
        request: Request<Streaming<v1::BlobBatch>>,
    ) -> Result<Response<Self::GetBlobsStream>, Status> {
        let mut batches = request.into_inner();
        let (out, stream) = mpsc::channel::<Result<v1::BlobChunk, Status>>(16);
        let script = self.script.clone();
        tokio::spawn(async move {
            while let Ok(Some(batch)) = batches.message().await {
                script.blob_batches.fetch_add(1, Ordering::Relaxed);
                let empty_for = *script.empty_blob_chunks_for.lock().unwrap();
                let started = Instant::now();
                while started.elapsed() < empty_for {
                    let chunk = v1::BlobChunk {
                        batch_id: batch.batch_id,
                        frames: Vec::<u8>::new().into(),
                        missing_blob_oids: Vec::<u8>::new().into(),
                        missing_lfs_ids: Vec::<u8>::new().into(),
                        last: false,
                    };
                    if out.send(Ok(chunk)).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let frames = script.blob_frames.lock().unwrap().clone();
                let chunk = v1::BlobChunk {
                    batch_id: batch.batch_id + script.batch_id_shift.load(Ordering::Relaxed),
                    frames: frames.into(),
                    missing_blob_oids: Vec::<u8>::new().into(),
                    missing_lfs_ids: Vec::<u8>::new().into(),
                    last: true,
                };
                if out.send(Ok(chunk)).await.is_err() {
                    break;
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    type GetSegmentsStream = Stream<v1::SegmentChunk>;

    async fn get_segments(
        &self,
        request: Request<v1::GetSegmentsRequest>,
    ) -> Result<Response<Self::GetSegmentsStream>, Status> {
        let request = request.into_inner();
        self.script
            .segment_requests
            .lock()
            .unwrap()
            .push((request.stream_id.to_vec(), request.offset));
        let steps = self.script.segments.lock().unwrap().pop_front().unwrap_or_default();
        let (out, stream) = mpsc::channel::<Result<v1::SegmentChunk, Status>>(16);
        tokio::spawn(async move {
            for step in steps {
                let message = match step {
                    Seg::Begin(id) => {
                        segment_chunk(v1::segment_chunk::Part::Begin(v1::SegmentsBegin {
                            stream_id: id.into(),
                        }))
                    }
                    Seg::Frames(bytes) => {
                        segment_chunk(v1::segment_chunk::Part::Frames(bytes.into()))
                    }
                    Seg::Repeat(bytes, long) => {
                        let started = Instant::now();
                        while started.elapsed() < long {
                            let part = v1::segment_chunk::Part::Frames(bytes.clone().into());
                            if out.send(segment_chunk(part)).await.is_err() {
                                return;
                            }
                        }
                        continue;
                    }
                    Seg::Partless => Ok(v1::SegmentChunk { part: None }),
                    Seg::Done(frames, bytes) => {
                        segment_chunk(v1::segment_chunk::Part::Done(v1::SegmentsDone {
                            frames,
                            bytes,
                        }))
                    }
                    Seg::Fail => Err(Status::unavailable("the liar broke the stream")),
                    Seg::Silence(long) => {
                        tokio::time::sleep(long).await;
                        continue;
                    }
                };
                if out.send(message).await.is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    async fn lease(
        &self,
        _request: Request<v1::LeaseRequest>,
    ) -> Result<Response<v1::LeaseResponse>, Status> {
        // One grant, for a commit nobody asked about.
        let grant = v1::LeaseGrant {
            commit: vec![7u8; 20].into(),
            state: v1::LeaseState::Granted as i32,
            kept_until_unix_secs: 1,
        };
        Ok(Response::new(v1::LeaseResponse { grants: vec![grant] }))
    }
}

/// The scripted server, on a loopback port until it is dropped.
pub(crate) struct LiarServer {
    pub(crate) script: Arc<Script>,
    address: SocketAddr,
    runtime: Option<tokio::runtime::Runtime>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl LiarServer {
    pub(crate) fn start() -> LiarServer {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("hr-fetch-liar")
            .enable_all()
            .build()
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let script = Arc::new(Script::default());
        script.resolve_items.store(1, Ordering::Relaxed);
        let service = HyperrepoServer::new(Liar { script: script.clone() })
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
        LiarServer { script, address, runtime: Some(runtime), stop: Some(stop) }
    }

    /// The endpoint a client connects to.
    pub(crate) fn endpoint(&self) -> String {
        format!("http://{}", self.address)
    }
}

impl Drop for LiarServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        // A stream a test left open must not keep the process alive.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}
