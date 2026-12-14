//! The agent socket: JSON requests and replies, and a blocking client.
//!
//! `hr` sends one [`Request`] in a `Call` frame and reads one [`Reply`]
//! in a `Result` frame, or an `Error` frame (`hr_common::frame`). The
//! agent takes the caller's uid and gid from the socket's peer
//! credentials: they choose the view and own the new worktree. A request
//! never names them.
//!
//! Versioning: [`CONTROL_API_VERSION`] is returned by `Hello`. A field may
//! be added with a default; a field or a variant is never removed or
//! changed within one version. A reader ignores a field it does not know
//! and refuses a variant it does not know: an older peer reads a newer
//! message with an added field, never one with an added variant. The
//! tests of this module and of [`crate::snapfs`] hold the JSON text of
//! every variant.
//!
//! Text limits: every string and every path in these messages is UTF-8,
//! because JSON is. A ref or branch name, and a path, that is not valid
//! UTF-8 cannot be named in a request: encoding the request fails. Git
//! and the kernel accept such names; whether hyperrepo must is open.

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hr_common::error::{Classify, ErrorKind};
use hr_common::frame::{self, FrameError, FrameKind};
use hr_common::{Slot, Tier, View, WorktreeId, WorktreeState};
use hr_core::Oid;
use serde::{Deserialize, Serialize};

use crate::text;

/// Version of the JSON messages in this module and in [`crate::snapfs`].
/// The hello replies carry it for people and for `hr doctor`. No peer
/// compares it today: what a peer checks is the version byte of every
/// frame (`hr_common::frame::PROTOCOL_VERSION`).
pub const CONTROL_API_VERSION: u32 = 1;

/// How a request names a worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeRef {
    /// By id.
    Id(#[serde(with = "text")] WorktreeId),
    /// By the name given at creation.
    Name(String),
    /// By a path at or below its slot, or the symlink a caller chose.
    Path(PathBuf),
}

/// A request to the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Who is there: versions, tier, health. Reply: [`Reply::Hello`].
    Hello,
    /// `hr create`. Reply: [`Reply::Created`].
    Create(CreateRequest),
    /// `hr remove`. Reply: [`Reply::Removed`].
    Remove(RemoveRequest),
    /// `hr fork`. Reply: [`Reply::Created`].
    Fork(ForkRequest),
    /// `hr attach`: mount records again. Reply: [`Reply::Attached`].
    Attach(AttachRequest),
    /// `hr detach`: unmount the volume's worktrees and sync. A busy
    /// worktree stays mounted and is named in the reply.
    /// Reply: [`Reply::Detached`].
    Detach,
    /// `hr list`. Reply: [`Reply::List`].
    List,
    /// The part of `hr status` only the agent knows: whether the session
    /// behind a worktree is healthy. Reply: [`Reply::Health`].
    Health(WorktreeQuery),
    /// `hr prefetch`: make a commit present, and optionally pre-warm it
    /// and bake its template. Reply: [`Reply::Prefetched`].
    Prefetch(PrefetchRequest),
    /// `hr doctor`. Reply: [`Reply::Doctor`].
    Doctor,
    /// `hr stats`: every counter of every process.
    /// Reply: [`Reply::Stats`].
    Stats,
    /// Stop the agent. Live worktrees stay mounted. Reply: [`Reply::Done`].
    Shutdown,
}

/// `hr create --base <ref|commit> [--branch b] [name]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateRequest {
    /// A ref name or a full commit id. UTF-8 only (see the module text).
    pub base: String,
    /// A branch to create at the base, or an existing unused branch at
    /// the base. `None` detaches HEAD. UTF-8 only.
    #[serde(default)]
    pub branch: Option<String>,
    /// The worktree's name. `None` uses the id.
    #[serde(default)]
    pub name: Option<String>,
    /// A path at which the caller wants the worktree: a symlink to the
    /// slot is made there.
    #[serde(default)]
    pub link: Option<PathBuf>,
}

/// `hr remove [--force] <worktree>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveRequest {
    /// The worktree.
    pub worktree: WorktreeRef,
    /// Skip the guard, and condemn the worktree when it is busy.
    #[serde(default)]
    pub force: bool,
}

/// `hr fork [--branch new] <worktree> [name]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkRequest {
    /// The source worktree.
    pub source: WorktreeRef,
    /// A new branch at the source's HEAD commit. `None` detaches HEAD.
    #[serde(default)]
    pub branch: Option<String>,
    /// The fork's name.
    #[serde(default)]
    pub name: Option<String>,
    /// A symlink path, as for create.
    #[serde(default)]
    pub link: Option<PathBuf>,
}

/// `hr attach [<worktree id>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachRequest {
    /// One parked worktree, or every live record of the volume.
    #[serde(default)]
    pub worktree: Option<WorktreeRef>,
}

/// A request about one worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeQuery {
    /// The worktree.
    pub worktree: WorktreeRef,
}

/// `hr prefetch <ref|commit> [--prewarm] [--template]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchRequest {
    /// A ref name or a full commit id.
    pub base: String,
    /// Fetch every blob, not only the trees.
    #[serde(default)]
    pub blobs: bool,
    /// Walk the commit through the mount afterwards (section 5.5).
    #[serde(default)]
    pub prewarm: bool,
    /// Bake the index template afterwards (section 7.3).
    #[serde(default)]
    pub template: bool,
}

/// A reply from the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    /// To [`Request::Hello`].
    Hello(HelloReply),
    /// To [`Request::Create`] and [`Request::Fork`].
    Created(CreateReply),
    /// To [`Request::Remove`].
    Removed(RemoveReply),
    /// To [`Request::Attach`].
    Attached(AttachReply),
    /// To [`Request::Detach`].
    Detached {
        /// Worktrees unmounted.
        unmounted: u32,
        /// Worktrees whose mount was busy and stayed mounted. Not empty
        /// means the volume is not detached; `hr detach` exits 1. The
        /// field has no default: a reply without it is refused, never
        /// read as a volume that detached.
        #[serde(with = "text::list")]
        busy: Vec<WorktreeId>,
    },
    /// To [`Request::List`].
    List {
        /// Every record of the volume, by id.
        worktrees: Vec<WorktreeInfo>,
    },
    /// To [`Request::Health`].
    Health(HealthReply),
    /// To [`Request::Prefetch`].
    Prefetched(PrefetchReply),
    /// To [`Request::Doctor`].
    Doctor(DoctorReport),
    /// To [`Request::Stats`].
    Stats(StatsReply),
    /// To requests with nothing to report.
    Done,
}

/// To [`Request::Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloReply {
    /// [`CONTROL_API_VERSION`] of the agent.
    pub api_version: u32,
    /// The agent's build version.
    pub agent_version: String,
    /// The tier the agent probed, or `None`: no tier is usable, or the
    /// probe could not finish yet (snapfs is down). Creates are refused
    /// until it is `Some`; `hr doctor` says which step is missing.
    #[serde(with = "text::option", default)]
    pub tier: Option<Tier>,
    /// The FUSE session generation snapfs last reported, `None` when it
    /// has not answered yet. It changes when the holder makes a new
    /// session: overlays of an older generation are dead.
    #[serde(default)]
    pub session: Option<u64>,
    /// Whether snapfs answered the agent's last probe.
    pub snapfs_up: bool,
    /// Whether the server answered the agent's last call.
    pub server_up: bool,
}

/// One worktree as `hr list` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    /// The id.
    #[serde(with = "text")]
    pub id: WorktreeId,
    /// The name.
    pub name: String,
    /// The state.
    #[serde(with = "text")]
    pub state: WorktreeState,
    /// The slot, when it holds one.
    #[serde(with = "text::option", default)]
    pub slot: Option<Slot>,
    /// The slot's path, when it holds one: the worktree's root.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// The commit of the snapshot below it.
    #[serde(with = "text")]
    pub base: Oid,
    /// The view of the snapshot below it.
    #[serde(with = "text")]
    pub view: View,
    /// The tier it was made in.
    #[serde(with = "text")]
    pub tier: Tier,
    /// Creation time, milliseconds since the Unix epoch.
    pub created_unix_ms: u64,
}

/// One timed step of an operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    /// The step's name: one of [`crate::event::step`].
    pub name: String,
    /// Its duration in nanoseconds.
    pub dur_ns: u64,
}

/// To [`Request::Create`] and [`Request::Fork`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateReply {
    /// The new worktree.
    pub worktree: WorktreeInfo,
    /// Whether the index came from a template.
    pub template_hit: bool,
    /// Network requests made for this creation (B-CREATE-NET-RPCS).
    pub net_requests: u64,
    /// The steps of section 11.1, in order.
    pub steps: Vec<Step>,
}

/// To [`Request::Remove`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveReply {
    /// The worktree that was removed.
    #[serde(with = "text")]
    pub id: WorktreeId,
    /// True when a forced removal found the mount busy: the worktree was
    /// detached lazily and its upper is deleted after the next boot.
    pub condemned: bool,
    /// The steps up to the reply.
    pub steps: Vec<Step>,
}

/// To [`Request::Attach`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachReply {
    /// Worktrees mounted.
    pub attached: Vec<WorktreeInfo>,
    /// Records that were not mounted, each with the reason.
    pub refused: Vec<AttachRefusal>,
}

/// A record attach did not mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachRefusal {
    /// The record.
    #[serde(with = "text")]
    pub id: WorktreeId,
    /// The stable machine id of the reason.
    pub code: String,
    /// The reason, for people.
    pub message: String,
}

/// To [`Request::Health`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReply {
    /// The worktree asked about.
    pub worktree: WorktreeInfo,
    /// Whether the overlay is mounted at the slot.
    pub mounted: bool,
    /// Whether the overlay's lower belongs to the current snapfs session
    /// (section 5.7: old overlays stay bound to a dead session).
    pub session_current: bool,
    /// Whether snapfs is serving.
    pub snapfs_up: bool,
}

/// To [`Request::Prefetch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchReply {
    /// The commit the base resolved to.
    #[serde(with = "text")]
    pub commit: Oid,
    /// Network requests made.
    pub net_requests: u64,
    /// Tree records fetched.
    pub trees: u64,
    /// Blobs fetched.
    pub blobs: u64,
    /// Whether the commit was pre-warmed.
    pub prewarmed: bool,
    /// Whether a template exists for it now.
    pub template: bool,
}

/// How bad a doctor finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// As designed.
    Ok,
    /// A fallback is in use, or something will fail later.
    Warning,
    /// Something is broken now.
    Failure,
}

/// One doctor finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// The stable id of the check, `doctor.<area>.<case>`.
    pub check: String,
    /// The result.
    pub severity: Severity,
    /// What was found and what to do.
    pub message: String,
}

/// To [`Request::Doctor`]: probes, checks and every fallback in use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    /// The tier in use, or `None` when the probe found none or could not
    /// finish.
    #[serde(with = "text::option", default)]
    pub tier: Option<Tier>,
    /// The kernel release string.
    pub kernel: String,
    /// Every check that ran, passed ones included.
    pub findings: Vec<Finding>,
}

/// The counters of one process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessCounters {
    /// `hyperrepod`, `snapfs` or `hr-holder`.
    pub process: String,
    /// Whether the process answered. A process that is down has no
    /// counters; a budget that needs them fails.
    pub up: bool,
    /// Every counter of `hr_common::Counter` by name, zeros included, and
    /// for snapfs the derived `snapfs.roundtrips`.
    pub counters: std::collections::BTreeMap<String, u64>,
}

/// To [`Request::Stats`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsReply {
    /// One entry per process, the agent first.
    pub processes: Vec<ProcessCounters>,
    /// Gauges: `store.bytes`, `store.trees`, `store.blobs`,
    /// `templates.count`, `worktrees.live`, `worktrees.parked`,
    /// `mirror.packs`.
    pub gauges: std::collections::BTreeMap<String, u64>,
}

/// Why a call to the agent or to snapfs failed.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The frame layer failed, or the peer answered with an error.
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// A message could not be encoded or decoded as JSON.
    #[error("control message: {0}")]
    Json(#[from] serde_json::Error),
}

impl Classify for ClientError {
    fn kind(&self) -> ErrorKind {
        match self {
            ClientError::Frame(error) => error.kind(),
            ClientError::Json(_) => ErrorKind::Invalid,
        }
    }

    fn code(&self) -> &'static str {
        match self {
            ClientError::Frame(error) => error.code(),
            ClientError::Json(_) => "control.json",
        }
    }
}

/// One request and one reply over a connected stream: the shared half of
/// the agent client and the snapfs client.
///
/// A reply is matched to its request by position only: no message
/// carries a request id. A call that did not read one whole reply
/// frame (the read bound passed, the peer closed, the frame was
/// malformed or of a kind no request gets) therefore shuts the stream
/// down in both directions before it returns its error. Without that,
/// the next call on the stream would take the late reply to this
/// request as its own. Every later call on the stream fails with an
/// `unavailable` error; the caller connects again. A reply that was read
/// whole (an `Error` frame, or a `Result` whose JSON does not decode)
/// leaves the stream usable.
pub fn call<Q: Serialize, R: for<'de> Deserialize<'de>>(
    stream: &mut UnixStream,
    request: &Q,
) -> Result<R, ClientError> {
    let mut payload = serde_json::to_vec(request)?;
    let exchanged = frame::write_frame(stream, FrameKind::Call, &payload)
        .and_then(|()| frame::read_frame(stream, &mut payload));
    let lost = match exchanged {
        Ok(Some(FrameKind::Result)) => return Ok(serde_json::from_slice(&payload)?),
        Ok(Some(FrameKind::Error)) => {
            return Err(FrameError::Remote(frame::decode_error(&payload)?).into());
        }
        Ok(Some(other)) => FrameError::Unexpected(other),
        Ok(None) => FrameError::Io(std::io::ErrorKind::UnexpectedEof.into()),
        Err(error) => error,
    };
    // Where the next reply starts is unknown from here on.
    let _ = stream.shutdown(Shutdown::Both);
    Err(lost.into())
}

/// Serve one connection of a control socket: for every `Call` frame,
/// decode the request, run `handler`, and write a `Result` frame or, for
/// an `Err`, an `Error` frame. Returns `Ok` when the peer closes between
/// two frames.
///
/// - A whole frame that is not a `Call`, or a body that does not decode,
///   is answered with an `invalid` error (`control.request`) and the
///   connection stays usable.
/// - A reply that cannot be encoded is answered with an `internal` error
///   (`control.reply`) and the connection stays usable.
/// - A frame this build cannot read (another protocol version, an
///   unknown kind, non-zero reserved bytes, a length over the limit) is
///   answered with an `Error` frame that carries the frame error's kind
///   and code (`unsupported` and `control.version` for another version,
///   as `hr_common::frame` states), and then the connection is closed:
///   where the next frame starts is unknown. The frame error is
///   returned.
/// - A socket error is returned and nothing is written.
///
/// The snapfs daemon serves its socket with this, and tests use it to
/// stand in for either daemon (a fake is a listener, a thread and a
/// closure). The agent does not: its socket also carries hook queries,
/// so `hyperrepod` has a loop of its own (`socket.rs`).
pub fn serve_connection<Q, R>(
    stream: &mut UnixStream,
    handler: &mut dyn FnMut(Q) -> Result<R, hr_common::ErrorInfo>,
) -> Result<(), ClientError>
where
    Q: for<'de> Deserialize<'de>,
    R: Serialize,
{
    let refusal = |kind: ErrorKind, code: &str, message: String| hr_common::ErrorInfo {
        kind,
        code: code.into(),
        message,
    };
    let mut payload = Vec::new();
    loop {
        let kind = match frame::read_frame(stream, &mut payload) {
            Ok(Some(kind)) => kind,
            Ok(None) => return Ok(()),
            Err(error) => {
                if !matches!(error, FrameError::Io(_)) {
                    let info = hr_common::ErrorInfo::of(&error);
                    // Best effort: the peer may be gone already.
                    let _ =
                        frame::write_frame(stream, FrameKind::Error, &frame::encode_error(&info));
                }
                return Err(error.into());
            }
        };
        let outcome = if kind == FrameKind::Call {
            serde_json::from_slice::<Q>(&payload)
                .map_err(|error| refusal(ErrorKind::Invalid, "control.request", error.to_string()))
                .and_then(&mut *handler)
                .and_then(|reply| {
                    serde_json::to_vec(&reply).map_err(|error| {
                        refusal(ErrorKind::Internal, "control.reply", error.to_string())
                    })
                })
        } else {
            Err(refusal(
                ErrorKind::Invalid,
                "control.request",
                format!("unexpected frame {kind:?}"),
            ))
        };
        match outcome {
            Ok(reply) => frame::write_frame(stream, FrameKind::Result, &reply)?,
            Err(info) => {
                frame::write_frame(stream, FrameKind::Error, &frame::encode_error(&info))?;
            }
        }
    }
}

/// A blocking client of the agent socket. No runtime, no threads.
#[derive(Debug)]
pub struct AgentClient {
    stream: UnixStream,
}

impl AgentClient {
    /// Connect to the agent. `timeout` bounds each read and write; a
    /// create at an unknown commit can take seconds, so `hr` passes a
    /// generous bound and the agent enforces its own. A call that runs
    /// into the bound ends the client: see [`call`].
    pub fn connect(socket: &Path, timeout: Option<Duration>) -> Result<AgentClient, ClientError> {
        let stream = UnixStream::connect(socket).map_err(FrameError::Io)?;
        stream.set_read_timeout(timeout).map_err(FrameError::Io)?;
        stream.set_write_timeout(timeout).map_err(FrameError::Io)?;
        Ok(AgentClient { stream })
    }

    /// Send one request and wait for its reply. After an error that is
    /// not a reply of the agent, every later call fails: see [`call`].
    pub fn call(&mut self, request: &Request) -> Result<Reply, ClientError> {
        call(&mut self.stream, request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pinned::pinned;

    #[test]
    fn requests_have_a_stable_json_form() {
        let request = Request::Create(CreateRequest {
            base: "refs/heads/main".into(),
            branch: None,
            name: Some("fix-login".into()),
            link: None,
        });
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(
            json,
            r#"{"op":"create","base":"refs/heads/main","branch":null,"name":"fix-login","link":null}"#
        );
        // A field left out takes its default: old clients keep working.
        let short: Request = serde_json::from_str(r#"{"op":"create","base":"main"}"#).unwrap();
        assert!(matches!(short, Request::Create(CreateRequest { name: None, .. })));
        assert_eq!(serde_json::to_string(&Request::List).unwrap(), r#"{"op":"list"}"#);
        let remove: Request =
            serde_json::from_str(r#"{"op":"remove","worktree":{"name":"fix-login"}}"#).unwrap();
        assert!(matches!(remove, Request::Remove(RemoveRequest { force: false, .. })));
    }

    #[test]
    fn replies_round_trip_with_typed_ids() {
        let info = WorktreeInfo {
            id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
            name: "fix-login".into(),
            state: WorktreeState::Live,
            slot: Slot::new(7),
            path: Some("/hr/wt/s007".into()),
            base: "deadbeef00000000000000000000000000000000".parse().unwrap(),
            view: View { contract: 1, uid: 1000, gid: 1000 },
            tier: Tier::Privileged,
            created_unix_ms: 1,
        };
        let reply = Reply::Created(CreateReply {
            worktree: info,
            template_hit: true,
            net_requests: 0,
            steps: vec![Step { name: "mount".into(), dur_ns: 280_000 }],
        });
        let json = serde_json::to_string(&reply).unwrap();
        assert!(
            json.contains(r#""slot":"s007""#) && json.contains(r#""view":"v1-1000-1000""#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<Reply>(&json).unwrap(), reply);
        assert!(serde_json::from_str::<Reply>(&json.replace("s007", "s7")).is_err());
    }

    #[test]
    fn the_client_speaks_frames() {
        let dir = std::env::temp_dir().join(format!("hr-api-client-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        // The server side is `serve_connection`, as snapfs and tests use it.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut calls = 0;
            serve_connection(&mut stream, &mut |request: Request| {
                assert_eq!(request, Request::Detach);
                calls += 1;
                if calls == 1 {
                    Ok(Reply::Done)
                } else {
                    Err(hr_common::ErrorInfo {
                        kind: ErrorKind::Refused,
                        code: "worktree.busy".into(),
                        message: "s007 is in use".into(),
                    })
                }
            })
            .unwrap();
            calls
        });
        let mut client = AgentClient::connect(&socket, Some(Duration::from_secs(5))).unwrap();
        assert_eq!(client.call(&Request::Detach).unwrap(), Reply::Done);
        let error = client.call(&Request::Detach).unwrap_err();
        assert_eq!((error.kind(), error.code()), (ErrorKind::Refused, "control.remote"));
        // The peer closing ends the server's loop.
        drop(client);
        assert_eq!(server.join().unwrap(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn info() -> WorktreeInfo {
        WorktreeInfo {
            id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
            name: "fix-login".into(),
            state: WorktreeState::Live,
            slot: Slot::new(7),
            path: Some("/hr/wt/s007".into()),
            base: "deadbeef00000000000000000000000000000000".parse().unwrap(),
            view: View { contract: 1, uid: 1000, gid: 1000 },
            tier: Tier::Privileged,
            created_unix_ms: 1,
        }
    }

    const INFO: &str = r#"{"id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","name":"fix-login","state":"live","slot":"s007","path":"/hr/wt/s007","base":"deadbeef00000000000000000000000000000000","view":"v1-1000-1000","tier":"privileged","created_unix_ms":1}"#;

    /// The position of a request's variant. The match has no wildcard: a
    /// new variant does not compile until it has a place here, and
    /// [`every_request_has_a_pinned_json_text`] then fails until it has
    /// a text.
    fn request_variant(request: &Request) -> usize {
        match request {
            Request::Hello => 0,
            Request::Create(_) => 1,
            Request::Remove(_) => 2,
            Request::Fork(_) => 3,
            Request::Attach(_) => 4,
            Request::Detach => 5,
            Request::List => 6,
            Request::Health(_) => 7,
            Request::Prefetch(_) => 8,
            Request::Doctor => 9,
            Request::Stats => 10,
            Request::Shutdown => 11,
        }
    }

    /// The same for replies.
    fn reply_variant(reply: &Reply) -> usize {
        match reply {
            Reply::Hello(_) => 0,
            Reply::Created(_) => 1,
            Reply::Removed(_) => 2,
            Reply::Attached(_) => 3,
            Reply::Detached { .. } => 4,
            Reply::List { .. } => 5,
            Reply::Health(_) => 6,
            Reply::Prefetched(_) => 7,
            Reply::Doctor(_) => 8,
            Reply::Stats(_) => 9,
            Reply::Done => 10,
        }
    }

    #[test]
    fn every_request_has_a_pinned_json_text() {
        let id: WorktreeId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
        let by_name = || WorktreeRef::Name("fix-login".into());
        let cases: Vec<(Request, &str)> = vec![
            (Request::Hello, r#"{"op":"hello"}"#),
            (
                Request::Create(CreateRequest {
                    base: "refs/heads/main".into(),
                    branch: Some("topic".into()),
                    name: None,
                    link: Some("/home/me/wt".into()),
                }),
                r#"{"op":"create","base":"refs/heads/main","branch":"topic","name":null,"link":"/home/me/wt"}"#,
            ),
            (
                Request::Remove(RemoveRequest { worktree: by_name(), force: true }),
                r#"{"op":"remove","worktree":{"name":"fix-login"},"force":true}"#,
            ),
            (
                Request::Fork(ForkRequest {
                    source: WorktreeRef::Id(id),
                    branch: None,
                    name: Some("copy".into()),
                    link: None,
                }),
                r#"{"op":"fork","source":{"id":"01ARZ3NDEKTSV4RRFFQ69G5FAV"},"branch":null,"name":"copy","link":null}"#,
            ),
            (
                Request::Attach(AttachRequest {
                    worktree: Some(WorktreeRef::Path("/hr/wt/s007/src".into())),
                }),
                r#"{"op":"attach","worktree":{"path":"/hr/wt/s007/src"}}"#,
            ),
            (Request::Detach, r#"{"op":"detach"}"#),
            (Request::List, r#"{"op":"list"}"#),
            (
                Request::Health(WorktreeQuery { worktree: by_name() }),
                r#"{"op":"health","worktree":{"name":"fix-login"}}"#,
            ),
            (
                Request::Prefetch(PrefetchRequest {
                    base: "main".into(),
                    blobs: true,
                    prewarm: false,
                    template: true,
                }),
                r#"{"op":"prefetch","base":"main","blobs":true,"prewarm":false,"template":true}"#,
            ),
            (Request::Doctor, r#"{"op":"doctor"}"#),
            (Request::Stats, r#"{"op":"stats"}"#),
            (Request::Shutdown, r#"{"op":"shutdown"}"#),
        ];
        let mut seen = [false; 12];
        for (request, text) in &cases {
            // How a request names its worktree is an enum written as a
            // one-key object, not a struct.
            pinned(request, text, &["worktree", "source"]);
            seen[request_variant(request)] = true;
        }
        assert_eq!(seen, [true; 12], "a request variant has no pinned text");

        // What a field left out means: the texts an older client sends.
        let short = |text: &str| serde_json::from_str::<Request>(text).unwrap();
        assert_eq!(
            short(r#"{"op":"create","base":"main"}"#),
            Request::Create(CreateRequest {
                base: "main".into(),
                branch: None,
                name: None,
                link: None
            })
        );
        assert_eq!(
            short(r#"{"op":"remove","worktree":{"name":"fix-login"}}"#),
            Request::Remove(RemoveRequest { worktree: by_name(), force: false })
        );
        assert_eq!(
            short(r#"{"op":"fork","source":{"name":"fix-login"}}"#),
            Request::Fork(ForkRequest { source: by_name(), branch: None, name: None, link: None })
        );
        assert_eq!(short(r#"{"op":"attach"}"#), Request::Attach(AttachRequest { worktree: None }));
        assert_eq!(
            short(r#"{"op":"prefetch","base":"main"}"#),
            Request::Prefetch(PrefetchRequest {
                base: "main".into(),
                blobs: false,
                prewarm: false,
                template: false
            })
        );
        // What has no default is required, and a variant this build does
        // not know is refused, not skipped.
        for refused in [
            r#"{"op":"create"}"#,
            r#"{"op":"remove"}"#,
            r#"{"op":"remove","worktree":{"inode":7}}"#,
            r#"{"op":"fork"}"#,
            r#"{"op":"health"}"#,
            r#"{"op":"prefetch"}"#,
            r#"{"op":"frobnicate"}"#,
            r#"{"base":"main"}"#,
        ] {
            assert!(serde_json::from_str::<Request>(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn every_reply_has_a_pinned_json_text() {
        let counters =
            |name: &str, value: u64| std::collections::BTreeMap::from([(name.to_owned(), value)]);
        let cases: Vec<(Reply, String)> = vec![
            (
                Reply::Hello(HelloReply {
                    api_version: 1,
                    agent_version: "0.0.0".into(),
                    tier: Some(Tier::Rootless),
                    session: Some(3),
                    snapfs_up: true,
                    server_up: false,
                }),
                r#"{"reply":"hello","api_version":1,"agent_version":"0.0.0","tier":"rootless","session":3,"snapfs_up":true,"server_up":false}"#.into(),
            ),
            (
                Reply::Created(CreateReply {
                    worktree: info(),
                    template_hit: true,
                    net_requests: 0,
                    steps: vec![Step { name: "mount".into(), dur_ns: 280_000 }],
                }),
                format!(
                    r#"{{"reply":"created","worktree":{INFO},"template_hit":true,"net_requests":0,"steps":[{{"name":"mount","dur_ns":280000}}]}}"#
                ),
            ),
            (
                Reply::Removed(RemoveReply { id: info().id, condemned: true, steps: Vec::new() }),
                r#"{"reply":"removed","id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","condemned":true,"steps":[]}"#.into(),
            ),
            (
                Reply::Attached(AttachReply {
                    attached: vec![info()],
                    refused: vec![AttachRefusal {
                        id: info().id,
                        code: "attach.session".into(),
                        message: "the session is gone".into(),
                    }],
                }),
                format!(
                    r#"{{"reply":"attached","attached":[{INFO}],"refused":[{{"id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","code":"attach.session","message":"the session is gone"}}]}}"#
                ),
            ),
            (
                Reply::Detached { unmounted: 2, busy: vec![info().id] },
                r#"{"reply":"detached","unmounted":2,"busy":["01ARZ3NDEKTSV4RRFFQ69G5FAV"]}"#.into(),
            ),
            (
                Reply::List { worktrees: vec![info()] },
                format!(r#"{{"reply":"list","worktrees":[{INFO}]}}"#),
            ),
            (
                Reply::Health(HealthReply {
                    worktree: info(),
                    mounted: true,
                    session_current: false,
                    snapfs_up: true,
                }),
                format!(
                    r#"{{"reply":"health","worktree":{INFO},"mounted":true,"session_current":false,"snapfs_up":true}}"#
                ),
            ),
            (
                Reply::Prefetched(PrefetchReply {
                    commit: info().base,
                    net_requests: 2,
                    trees: 9,
                    blobs: 4,
                    prewarmed: false,
                    template: true,
                }),
                r#"{"reply":"prefetched","commit":"deadbeef00000000000000000000000000000000","net_requests":2,"trees":9,"blobs":4,"prewarmed":false,"template":true}"#.into(),
            ),
            (
                Reply::Doctor(DoctorReport {
                    tier: None,
                    kernel: "6.12.0".into(),
                    // One finding of each severity: all three texts.
                    findings: [
                        ("doctor.store.version", Severity::Ok, "as designed"),
                        ("doctor.fuse.passthrough", Severity::Warning, "a fallback is in use"),
                        ("doctor.snapfs.up", Severity::Failure, "snapfs does not answer"),
                    ]
                    .map(|(check, severity, message)| Finding {
                        check: check.into(),
                        severity,
                        message: message.into(),
                    })
                    .to_vec(),
                }),
                r#"{"reply":"doctor","tier":null,"kernel":"6.12.0","findings":[{"check":"doctor.store.version","severity":"ok","message":"as designed"},{"check":"doctor.fuse.passthrough","severity":"warning","message":"a fallback is in use"},{"check":"doctor.snapfs.up","severity":"failure","message":"snapfs does not answer"}]}"#.into(),
            ),
            (
                Reply::Stats(StatsReply {
                    processes: vec![ProcessCounters {
                        process: "hyperrepod".into(),
                        up: true,
                        counters: counters("events.dropped", 0),
                    }],
                    gauges: counters("worktrees.live", 1),
                }),
                r#"{"reply":"stats","processes":[{"process":"hyperrepod","up":true,"counters":{"events.dropped":0}}],"gauges":{"worktrees.live":1}}"#.into(),
            ),
            (Reply::Done, r#"{"reply":"done"}"#.into()),
        ];
        let mut seen = [false; 11];
        for (reply, text) in &cases {
            // Every object of a reply is a struct (the worktree, each
            // step, refusal, finding and process) but for the two maps.
            pinned(reply, text, &["counters", "gauges"]);
            seen[reply_variant(reply)] = true;
        }
        assert_eq!(seen, [true; 11], "a reply variant has no pinned text");

        // Fields with a default: what an older agent leaves out.
        let hello: Reply = serde_json::from_str(
            r#"{"reply":"hello","api_version":1,"agent_version":"0","snapfs_up":false,"server_up":false}"#,
        )
        .unwrap();
        assert!(matches!(hello, Reply::Hello(HelloReply { tier: None, session: None, .. })));
        let bare = INFO.replace(r#""slot":"s007","path":"/hr/wt/s007","#, "");
        let listed: Reply =
            serde_json::from_str(&format!(r#"{{"reply":"list","worktrees":[{bare}]}}"#)).unwrap();
        assert_eq!(
            listed,
            Reply::List { worktrees: vec![WorktreeInfo { slot: None, path: None, ..info() }] }
        );
        // Fail closed: a detach reply that does not say which worktrees
        // stayed mounted is not read as "none did"; other severities and
        // replies than the known ones are refused.
        for refused in [
            r#"{"reply":"detached","unmounted":2}"#,
            r#"{"reply":"detached","busy":[]}"#,
            r#"{"reply":"removed","id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","steps":[]}"#,
            r#"{"reply":"doctor","kernel":"6.12.0","findings":[{"check":"c","severity":"fatal","message":"m"}]}"#,
            r#"{"reply":"frobnicated"}"#,
            r#"{"done":true}"#,
        ] {
            assert!(serde_json::from_str::<Reply>(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_name_or_path_that_is_not_utf8_fails_to_encode() {
        use std::os::unix::ffi::OsStrExt;
        // The limit the module text states, as an error and never a
        // changed name.
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/caf\xe9"));
        let create = Request::Create(CreateRequest {
            base: "main".into(),
            branch: None,
            name: None,
            link: Some(path.clone()),
        });
        assert!(serde_json::to_vec(&create).is_err());
        let remove =
            Request::Remove(RemoveRequest { worktree: WorktreeRef::Path(path), force: false });
        assert!(serde_json::to_vec(&remove).is_err());
    }

    /// A served pair of sockets: the client end, and the thread that runs
    /// `serve_connection` over the other end and returns its result as
    /// (kind, code) with the number of requests the handler saw.
    type Served = std::thread::JoinHandle<(Result<(), (ErrorKind, &'static str)>, u32)>;

    fn served(
        mut answer: impl FnMut(u32, Request) -> Result<Reply, hr_common::ErrorInfo> + Send + 'static,
    ) -> (UnixStream, Served) {
        let (mut server, client) = UnixStream::pair().unwrap();
        let bound = Some(Duration::from_secs(20));
        server.set_read_timeout(bound).unwrap();
        client.set_read_timeout(bound).unwrap();
        let thread = std::thread::spawn(move || {
            let mut calls = 0;
            let result = serve_connection(&mut server, &mut |request: Request| {
                calls += 1;
                answer(calls, request)
            })
            .map_err(|error| (error.kind(), error.code()));
            (result, calls)
        });
        (client, thread)
    }

    /// Read one frame as (kind, error kind and code when it is an error
    /// frame, payload).
    fn read_reply(client: &mut UnixStream) -> (FrameKind, Option<(ErrorKind, String)>, Vec<u8>) {
        let mut payload = Vec::new();
        let kind = frame::read_frame(client, &mut payload).unwrap().unwrap();
        let error = (kind == FrameKind::Error).then(|| {
            let info = frame::decode_error(&payload).unwrap();
            (info.kind, info.code)
        });
        (kind, error, payload)
    }

    #[test]
    fn a_whole_frame_that_is_no_request_is_refused_and_the_connection_stays_usable() {
        let (mut client, thread) = served(|_, _| Ok(Reply::Done));
        let invalid = Some((ErrorKind::Invalid, "control.request".to_owned()));
        for (kind, body) in [
            (FrameKind::Result, &br#"{"reply":"done"}"#[..]),
            (FrameKind::Error, &b"\x02\x00"[..]),
            (FrameKind::FsmonitorQuery, &b"01ARZ3NDEKTSV4RRFFQ69G5FAV\x02"[..]),
            (FrameKind::FsmonitorAnswer, &b""[..]),
            (FrameKind::Call, &b"not json"[..]),
            (FrameKind::Call, &br#"{"op":"frobnicate"}"#[..]),
            (FrameKind::Call, &b""[..]),
        ] {
            frame::write_frame(&mut client, kind, body).unwrap();
            let (got, error, _) = read_reply(&mut client);
            assert_eq!((got, error), (FrameKind::Error, invalid.clone()), "{kind:?} {body:?}");
        }
        // The handler saw none of them, and the next request is served.
        assert_eq!(call::<_, Reply>(&mut client, &Request::List).unwrap(), Reply::Done);
        drop(client);
        assert_eq!(thread.join().unwrap(), (Ok(()), 1));
    }

    #[test]
    fn a_frame_that_cannot_be_read_is_answered_with_its_error_and_the_connection_closed() {
        let body = br#"{"op":"list"}"#;
        let header = |length: u32, version: u8, kind: u8, reserved: u8| {
            let mut wire = length.to_le_bytes().to_vec();
            wire.extend_from_slice(&[version, kind, reserved, 0]);
            wire
        };
        let length = u32::try_from(body.len()).unwrap();
        let call_kind = FrameKind::Call as u8;
        for (head, kind, code) in [
            // `hr_common::frame`: "A peer that receives another version
            // answers with an `Error` frame of kind `Unsupported` and
            // closes."
            (header(length, 2, call_kind, 0), ErrorKind::Unsupported, "control.version"),
            (header(length, 0, call_kind, 0), ErrorKind::Unsupported, "control.version"),
            (header(length, 1, 0x7f, 0), ErrorKind::Invalid, "control.malformed"),
            (header(length, 1, call_kind, 1), ErrorKind::Invalid, "control.malformed"),
            (
                header(frame::MAX_PAYLOAD + 1, 1, call_kind, 0),
                ErrorKind::Invalid,
                "control.malformed",
            ),
        ] {
            let (mut client, thread) = served(|_, _| Ok(Reply::Done));
            let mut wire = head.clone();
            wire.extend_from_slice(body);
            std::io::Write::write_all(&mut client, &wire).unwrap();
            let (got, error, _) = read_reply(&mut client);
            assert_eq!((got, error), (FrameKind::Error, Some((kind, code.to_owned()))), "{head:?}");
            // The server is gone: it returned the same error and ran no
            // handler. Nothing more arrives.
            assert_eq!(thread.join().unwrap(), (Err((kind, code)), 0), "{head:?}");
            let mut rest = Vec::new();
            assert!(!matches!(frame::read_frame(&mut client, &mut rest), Ok(Some(_))), "{head:?}");
        }
        // A peer that goes away inside a frame gets nothing and is an
        // `unavailable` error for the caller.
        let (mut client, thread) = served(|_, _| Ok(Reply::Done));
        std::io::Write::write_all(&mut client, &header(length, 1, call_kind, 0)[..5]).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        assert!(frame::read_frame(&mut client, &mut Vec::new()).unwrap().is_none());
        assert_eq!(thread.join().unwrap(), (Err((ErrorKind::Unavailable, "control.io")), 0));
    }

    #[test]
    fn a_reply_that_cannot_be_encoded_is_an_internal_error_frame() {
        // JSON object keys are strings: this reply cannot be encoded.
        type Unencodable = std::collections::BTreeMap<(u8, u8), u8>;
        let (mut server, mut client) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let thread = std::thread::spawn(move || {
            let mut calls = 0u32;
            let result = serve_connection(&mut server, &mut |_: Request| {
                calls += 1;
                let mut reply = Unencodable::new();
                if calls == 1 {
                    reply.insert((1, 2), 0);
                }
                Ok(reply)
            });
            (result.is_ok(), calls)
        });
        let error = call::<_, serde_json::Value>(&mut client, &Request::List).unwrap_err();
        assert_eq!((error.kind(), error.code()), (ErrorKind::Internal, "control.remote"));
        let ClientError::Frame(FrameError::Remote(info)) = &error else { panic!("{error:?}") };
        assert_eq!(info.code, "control.reply");
        // The connection stays usable: the second reply is an empty map.
        let empty: serde_json::Value = call(&mut client, &Request::List).unwrap();
        assert_eq!(empty, serde_json::json!({}));
        drop(client);
        assert_eq!(thread.join().unwrap(), (true, 2));
    }

    #[test]
    fn a_stream_is_dead_after_a_call_that_lost_its_reply() {
        // No message carries a request id: the reply to the first request
        // arrives after the client's bound and must not answer the second.
        // The peer holds its reply until the client has given up, so no
        // step of this test depends on how fast either side runs.
        let (mut peer, mut client) = UnixStream::pair().unwrap();
        let (give_up, gave_up) = std::sync::mpsc::channel::<()>();
        let (late, was_late) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let mut payload = Vec::new();
            let mut requests = 0;
            while let Ok(Some(_)) = frame::read_frame(&mut peer, &mut payload) {
                requests += 1;
                if requests == 1 {
                    gave_up.recv().unwrap();
                    let reply = serde_json::to_vec(&Reply::List { worktrees: vec![info()] });
                    // The late reply. Whether the write still succeeds
                    // is the client's doing.
                    let _ = frame::write_frame(&mut peer, FrameKind::Result, &reply.unwrap());
                    late.send(()).unwrap();
                } else {
                    let done = serde_json::to_vec(&Reply::Done).unwrap();
                    let _ = frame::write_frame(&mut peer, FrameKind::Result, &done);
                }
            }
            requests
        });
        client.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let first = call::<_, Reply>(&mut client, &Request::List).unwrap_err();
        assert_eq!((first.kind(), first.code()), (ErrorKind::Unavailable, "control.io"));
        give_up.send(()).unwrap();
        was_late.recv().unwrap();
        // The bound of the later calls. On Linux a socket that was shut
        // down takes it. macOS refuses to set an option on a socket that
        // was shut down in both directions (`setsockopt` gives EINVAL),
        // which is what `call` did to this one; a read of such a socket
        // ends at once and needs no bound. A `call` that left the stream
        // open gets the bound on both platforms, and fails below.
        if let Err(error) = client.set_read_timeout(Some(Duration::from_secs(20))) {
            let shut_down = error.kind() == std::io::ErrorKind::InvalidInput;
            assert!(cfg!(target_os = "macos") && shut_down, "{error}");
        }
        for request in [Request::Detach, Request::Hello] {
            let later = call::<_, Reply>(&mut client, &request);
            let error = later.expect_err("a call on a stream that lost a reply was answered");
            assert_eq!((error.kind(), error.code()), (ErrorKind::Unavailable, "control.io"));
        }
        // The peer saw one request: the later ones never reached it.
        assert_eq!(thread.join().unwrap(), 1);

        // A reply that was read whole leaves the stream usable: a remote
        // error, and a result of another shape than the caller asked for.
        let (mut client, thread) = served(|calls, _| {
            if calls == 1 {
                Err(hr_common::ErrorInfo {
                    kind: ErrorKind::Refused,
                    code: "worktree.busy".into(),
                    message: "s007 is in use".into(),
                })
            } else {
                Ok(Reply::Done)
            }
        });
        assert_eq!(
            call::<_, Reply>(&mut client, &Request::Detach).unwrap_err().code(),
            "control.remote"
        );
        let shape = call::<_, crate::snapfs::SnapfsReply>(&mut client, &Request::Detach);
        assert_eq!(shape.unwrap(), crate::snapfs::SnapfsReply::Done);
        let wrong = call::<_, Vec<u8>>(&mut client, &Request::Detach).unwrap_err();
        assert_eq!((wrong.kind(), wrong.code()), (ErrorKind::Invalid, "control.json"));
        assert_eq!(call::<_, Reply>(&mut client, &Request::Detach).unwrap(), Reply::Done);
        drop(client);
        assert_eq!(thread.join().unwrap(), (Ok(()), 4));

        // A peer that answers with a frame no request gets, or closes
        // before it answers, also ends the stream. The peer stays and
        // would answer every later request: that none reaches it is the
        // client's doing. (This block once had a peer that left after one
        // more read, and passed without the shutdown in `call`.)
        for answer in [Some(FrameKind::Call), None] {
            let (mut peer, mut client) = UnixStream::pair().unwrap();
            client.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let thread = std::thread::spawn(move || {
                let mut payload = Vec::new();
                let mut requests = 0;
                while let Ok(Some(_)) = frame::read_frame(&mut peer, &mut payload) {
                    requests += 1;
                    let Some(kind) = answer else { break };
                    let sent = if requests == 1 {
                        frame::write_frame(&mut peer, kind, b"{}")
                    } else {
                        frame::write_frame(&mut peer, FrameKind::Result, br#"{"reply":"done"}"#)
                    };
                    if sent.is_err() {
                        break;
                    }
                }
                requests
            });
            let error = call::<_, Reply>(&mut client, &Request::List).unwrap_err();
            let want = match answer {
                Some(_) => (ErrorKind::Invalid, "control.unexpected"),
                None => (ErrorKind::Unavailable, "control.io"),
            };
            assert_eq!((error.kind(), error.code()), want);
            let later = call::<_, Reply>(&mut client, &Request::List);
            let later = later.expect_err("a call on a stream that lost its place was answered");
            assert_eq!((later.kind(), later.code()), (ErrorKind::Unavailable, "control.io"));
            assert_eq!(thread.join().unwrap(), 1, "a later request reached the peer");
        }
    }

    #[test]
    fn the_client_gives_up_at_its_bound_and_is_dead_afterwards() {
        // A silent agent is what the bound is for. The peer accepts and
        // then neither reads nor writes, until the test lets it go (or
        // 30 s have passed, so that a client without a bound fails this
        // test and does not hang it).
        let dir = std::env::temp_dir().join(format!("hr-api-bound-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let bound = Duration::from_millis(300);
        // A small request is written whole and its reply never comes: the
        // read bound. A request of 8 MiB does not fit the socket's buffer
        // and the peer does not read: the write bound.
        let small = Request::List;
        let large = Request::Create(CreateRequest {
            base: "x".repeat(8 << 20),
            branch: None,
            name: None,
            link: None,
        });
        for (what, request) in [("read", small), ("write", large)] {
            let (release, released) = std::sync::mpsc::channel::<()>();
            let listener = &listener;
            let peer = std::thread::scope(|scope| {
                let peer = scope.spawn(move || {
                    let (stream, _) = listener.accept().unwrap();
                    let _ = released.recv_timeout(Duration::from_secs(30));
                    drop(stream);
                });
                let mut client = AgentClient::connect(&socket, Some(bound)).unwrap();
                let began = std::time::Instant::now();
                let error = client.call(&request).unwrap_err();
                let waited = began.elapsed();
                assert_eq!(
                    (error.kind(), error.code()),
                    (ErrorKind::Unavailable, "control.io"),
                    "{what}: {error}"
                );
                // The bound is the one that was passed: not shorter (but
                // for the kernel's timer tick) and nowhere near the peer's
                // 30 s.
                assert!(
                    waited >= bound / 2 && waited < Duration::from_secs(10),
                    "{what}: {waited:?}"
                );
                // The client is dead: the next call fails at once and does
                // not wait for a reply.
                let began = std::time::Instant::now();
                let later = client.call(&Request::Hello).unwrap_err();
                assert_eq!((later.kind(), later.code()), (ErrorKind::Unavailable, "control.io"));
                assert!(began.elapsed() < bound / 2, "{what}: {:?}", began.elapsed());
                release.send(()).unwrap();
                peer.join()
            });
            peer.unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
