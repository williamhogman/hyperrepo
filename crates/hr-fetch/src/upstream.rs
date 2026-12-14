//! The server as the node sees it, without a transport.
//!
//! One method per call of the protocol (architecture, section 9.2). Each
//! method is one network request in the sense of the budgets, except
//! [`Upstream::get_blobs`], where one call is one batch message on a
//! shared stream: still one request.
//!
//! An unknown enum value from a newer server is read as unspecified and
//! fails the item it belongs to; a stream message with no part this
//! build knows ends the call with [`UpstreamError::Malformed`]. Neither
//! is ever skipped.
//!
//! Implementations: `GrpcUpstream` (tonic) and `FakeUpstream` (tests).
//! A method blocks until the call ends, the peer fails or the
//! implementation's own bound passes; it never blocks without bound.
//! A stream call also ends when its sink's deadline passes
//! ([`TreeSink::deadline`], [`FrameSink::deadline`]): the sink refuses
//! what arrives after it, and `GrpcUpstream` stops waiting at it.

use std::time::{Duration, Instant};

use hr_common::error::{Classify, ErrorKind};
use hr_core::{ContentId, Oid};

/// What the server said about itself in a `ResolveRef` response: for
/// `hr doctor` and for the mirror URL. Versions are not negotiated with
/// it: every call of every implementation states the protocol version
/// and the store format the node reads, and a server that differs
/// refuses the call ([`UpstreamError::Version`]). A process that never
/// resolves (snapfs, when the agent passes the root tree) is covered all
/// the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    /// The protocol version the server speaks.
    pub protocol_version: u32,
    /// `hr_store::FORMAT_VERSION` of what the server sends.
    pub store_format_version: u32,
    /// The git URL of the server's mirror.
    pub mirror_url: String,
    /// The server's build version.
    pub server_version: String,
}

/// Whether the server can serve a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IngestState {
    /// Trees and blobs are in the server store.
    Ingested,
    /// Known and not yet ingested.
    Pending,
    /// No such ref or commit.
    Unknown,
    /// Refused for lazy mounting (architecture, section 7.6).
    Refused,
}

/// A `ResolveRef` request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefQuery {
    /// Full ref names.
    pub refs: Vec<String>,
    /// Commit ids.
    pub commits: Vec<Oid>,
    /// Ask the server to ingest what is not ingested and to answer when
    /// it is.
    pub ingest: bool,
}

/// One item of a `ResolveRef` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The ref asked for, `None` for a commit query.
    pub name: Option<String>,
    /// The commit, `None` for an unknown ref.
    pub commit: Option<Oid>,
    /// The root tree, present when `state` is `Ingested`.
    pub root_tree: Option<Oid>,
    /// Whether the commit can be mounted.
    pub state: IngestState,
    /// The reason when `state` is `Refused`.
    pub refusal: String,
}

/// A `ResolveRef` response: refs in request order, then commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// The server's versions.
    pub server: ServerInfo,
    /// One item per query item.
    pub items: Vec<Resolved>,
}

/// One event of a `WatchRefs` stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefEvent {
    /// Strictly increasing. The node stores the cursor of the last event
    /// it handled and resumes after it.
    pub cursor: u64,
    /// The ref, `None` for a heartbeat.
    pub name: Option<String>,
    /// The old commit, `None` when the ref was created.
    pub old_commit: Option<Oid>,
    /// The new commit, `None` when the ref was deleted.
    pub new_commit: Option<Oid>,
    /// The root tree of the new commit.
    pub root_tree: Option<Oid>,
    /// When the server finished the ingest, milliseconds since the Unix
    /// epoch.
    pub ingested_unix_ms: u64,
    /// The server no longer has the events after the requested cursor.
    pub reset: bool,
}

/// What a stream consumer wants next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Keep the stream open.
    Continue,
    /// Close the stream; the call returns `Ok`.
    Stop,
}

/// A `GetTrees` or `GetSegments` request: a closure delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaRequest {
    /// The root tree wanted.
    pub root_tree: Oid,
    /// Roots whose whole closure the node holds: at most 16.
    pub have_roots: Vec<Oid>,
    /// The commit of the root, for the ignore and attribute blobs.
    pub commit: Option<Oid>,
}

/// What a consumer refused. The call ends with
/// [`UpstreamError::Rejected`], and nothing of the transfer is published.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Rejected(pub String);

/// Receives a `GetTrees` stream.
pub trait TreeSink {
    /// One hr-store tree record, verbatim.
    fn record(&mut self, record: &[u8]) -> Result<(), Rejected>;

    /// A piece of the byte stream of ignore and attribute blob frames.
    /// Pieces arrive in order and are split at frame boundaries by the
    /// receiver (`hr_store::Frame::split_first`).
    fn aux_frames(&mut self, piece: &[u8]) -> Result<(), Rejected>;

    /// The instant after which the receiver takes nothing more of the
    /// stream, if it has one. A sink refuses what arrives after it; an
    /// implementation that waits for the server waits no longer than
    /// this for the next message, so that a stream that goes silent,
    /// or sends messages that carry nothing, ends then too.
    fn deadline(&self) -> Option<Instant> {
        None
    }
}

/// Receives the frame stream of one blob batch or one segment transfer.
pub trait FrameSink {
    /// A piece of the byte stream of whole hr-store frames, in order.
    fn frames(&mut self, piece: &[u8]) -> Result<(), Rejected>;

    /// The instant after which the receiver takes nothing more of the
    /// stream, if it has one: see [`TreeSink::deadline`].
    fn deadline(&self) -> Option<Instant> {
        None
    }
}

/// The end of a `GetTrees` stream. The receiver holds the stream to
/// both counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreesDone {
    /// Tree records sent.
    pub records: u64,
    /// Frames of ignore and attribute blobs sent.
    pub aux_blobs: u64,
}

/// The end of one blob batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobsDone {
    /// Ids of the batch the server does not hold.
    pub missing: Vec<ContentId>,
}

/// How a segment stream is cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentMode {
    /// What the have roots do not reach, in ingest order.
    Delta,
    /// Everything the root reaches, in path order.
    Checkpoint,
}

/// Where a segment transfer stands: what a resume sends. A new transfer
/// starts with [`SegmentCursor::default`]. The implementation fills in
/// the stream id from the stream's first message and advances `offset`
/// as it hands bytes to the sink, so that after a failure the cursor
/// says where to resume. A server that would no longer produce that
/// stream refuses the resume ([`UpstreamError::StreamChanged`]); the
/// caller then drops what it holds unverified and starts again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SegmentCursor {
    /// The id of the byte stream; empty before the first message.
    pub stream_id: Vec<u8>,
    /// Bytes of the stream handed to the sink so far.
    pub offset: u64,
}

/// The end of a segment stream. The receiver holds the stream to both
/// counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentsDone {
    /// Frames in the whole stream, from its first byte.
    pub frames: u64,
    /// Bytes in the whole stream.
    pub bytes: u64,
}

/// One grant of a `Lease` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseGrant {
    /// The commit.
    pub commit: Oid,
    /// Kept until this instant, seconds since the Unix epoch; `None` when
    /// the server does not have the commit.
    pub kept_until_unix_secs: Option<u64>,
}

/// Why a call to the server failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpstreamError {
    /// The server could not be reached, the connection broke, or a stream
    /// ended without its final message.
    #[error("server unavailable: {0}")]
    Unavailable(String),
    /// The call did not end within its bound.
    #[error("server call timed out after {0:?}")]
    Timeout(Duration),
    /// The server answered with a failure status.
    #[error("server refused the call: {0}")]
    Status(String),
    /// The server sent something the schema forbids: a wrong id length, a
    /// missing part.
    #[error("server sent a malformed message: {0}")]
    Malformed(String),
    /// The server speaks another protocol version or stores another
    /// format than the one this node reads. Raised by any call.
    #[error("server version mismatch: {0}")]
    Version(String),
    /// A `GetSegments` resume named a stream the server no longer
    /// produces: start again at offset zero.
    #[error("the segment stream changed on the server")]
    StreamChanged,
    /// The consumer refused what arrived: it failed verification.
    #[error("transfer rejected: {0}")]
    Rejected(#[from] Rejected),
}

impl Classify for UpstreamError {
    fn kind(&self) -> ErrorKind {
        match self {
            UpstreamError::Unavailable(_) | UpstreamError::Timeout(_) => ErrorKind::Unavailable,
            UpstreamError::Status(_) | UpstreamError::StreamChanged => ErrorKind::Refused,
            UpstreamError::Malformed(_) | UpstreamError::Rejected(_) => ErrorKind::Corrupt,
            UpstreamError::Version(_) => ErrorKind::Unsupported,
        }
    }

    fn code(&self) -> &'static str {
        match self {
            UpstreamError::Unavailable(_) => "upstream.unavailable",
            UpstreamError::Timeout(_) => "upstream.timeout",
            UpstreamError::Status(_) => "upstream.status",
            UpstreamError::Malformed(_) => "upstream.malformed",
            UpstreamError::Version(_) => "upstream.version",
            UpstreamError::StreamChanged => "upstream.stream_changed",
            UpstreamError::Rejected(_) => "upstream.rejected",
        }
    }
}

/// The server. See the module documentation.
pub trait Upstream: Send + Sync {
    /// `ResolveRef`: many names per call.
    fn resolve(&self, query: &RefQuery) -> Result<Resolution, UpstreamError>;

    /// `WatchRefs`: calls `on_event` for every event after `cursor` until
    /// it returns [`Flow::Stop`] or the stream fails. Heartbeats are
    /// passed on, so that the consumer can notice shutdown.
    fn watch_refs(
        &self,
        patterns: &[String],
        cursor: u64,
        on_event: &mut dyn FnMut(RefEvent) -> Flow,
    ) -> Result<(), UpstreamError>;

    /// `GetTrees`: one closure delta. Succeeds only when the stream ended
    /// with its final message.
    fn get_trees(
        &self,
        request: &DeltaRequest,
        sink: &mut dyn TreeSink,
    ) -> Result<TreesDone, UpstreamError>;

    /// `GetBlobs`: one batch. The implementation multiplexes batches over
    /// at most four streams; a caller may call this from several threads.
    fn get_blobs(
        &self,
        ids: &[ContentId],
        sink: &mut dyn FrameSink,
    ) -> Result<BlobsDone, UpstreamError>;

    /// `GetSegments`: a bulk frame stream, started or resumed at
    /// `cursor`, which is advanced as bytes reach the sink.
    fn get_segments(
        &self,
        request: &DeltaRequest,
        mode: SegmentMode,
        cursor: &mut SegmentCursor,
        sink: &mut dyn FrameSink,
    ) -> Result<SegmentsDone, UpstreamError>;

    /// `Lease`: every commit the node needs kept, in one call.
    fn lease(&self, commits: &[Oid], duration: Duration) -> Result<Vec<LeaseGrant>, UpstreamError>;
}
