//! The control socket.
//!
//! `<run>/agent.sock`, a Unix stream socket. A connection carries
//! requests in sequence; the hook sends exactly one. Per request: read
//! one frame, dispatch by kind (`FsmonitorQuery` to
//! [`Agent::fsmonitor`], `Call` to [`Agent::handle`]), write one frame.
//! The caller is who the kernel says it is: the peer credentials of
//! the connection, read once when it is accepted.
//!
//! The loop is this module's own and not
//! `hr_api::control::serve_connection`: that one answers every frame
//! that is not a `Call` as invalid, and this socket carries hook
//! queries too. Its rules for a bad frame are the same.
//!
//! ## Lanes
//!
//! A hook query must not wait behind slow requests: a hook that waits
//! out its 5 s bound makes git scan and leaves an empty token, so the
//! next answer is `/` (B-SLASH-SHARE). There is no shared pool to run
//! out of:
//!
//! - every connection gets a thread of its own, up to
//!   [`MAX_CONNECTIONS`]; beyond that a connection is closed at once;
//! - a request that waits for the network, for snapfs or for a git
//!   subprocess takes a permit of the [`SlowLane`] for that part only:
//!   at most [`SLOW_RUNNING`] such parts run, at most [`SLOW_QUEUED`]
//!   wait, and one more is refused at once with `unavailable`
//!   (`agent.overloaded`). [`lane`] says which requests these are;
//! - a hook query and a create at a live commit take no permit. The
//!   connections the slow lane can hold are fewer than
//!   [`MAX_CONNECTIONS`] by [`HOOK_RESERVE`], so slow requests cannot
//!   use up the threads a hook needs.
//!
//! In-flight requests at shutdown: the accept thread stops, connection
//! threads finish the request they are in (bounded by the request's own
//! bound) and close. A hook that connects after that gets a connection
//! error and exits non-zero. Nothing is queued across a restart.
//!
//! The socket file is mode 0666 and its directory must let every user
//! pass: a hook runs as the worktree's owner. What only root may enter
//! is the snapshot mount below the run directory, which the holder
//! mounts without `allow_other`.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hr_api::control::Request;
use hr_common::error::ErrorKind;
use hr_common::frame::{self, FrameKind, FsmonitorQuery, HOOK_TIMEOUT};
use hr_common::{Counter, ErrorInfo};

use crate::AgentError;
use crate::agent::Agent;

/// Most connection threads at once.
pub const MAX_CONNECTIONS: usize = 256;

/// Slow parts of requests that run at once.
pub const SLOW_RUNNING: usize = 32;

/// Slow parts of requests that wait for a permit.
pub const SLOW_QUEUED: usize = 96;

/// Connection threads that slow requests can never hold.
pub const HOOK_RESERVE: usize = MAX_CONNECTIONS - SLOW_RUNNING - SLOW_QUEUED;

// Slow requests, running and waiting, leave the hook its reserve.
const _: () = assert!(SLOW_RUNNING + SLOW_QUEUED + HOOK_RESERVE <= MAX_CONNECTIONS);
const _: () = assert!(HOOK_RESERVE >= 64);

/// How a request uses the slow lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// Answered from memory: never takes a permit.
    Fast,
    /// Takes a permit only for the part that leaves the agent: a create
    /// at a commit that is not live (resolve, mirror fetch,
    /// `EnsureSnapshot`).
    SlowWhenCold,
    /// Runs git, calls snapfs or the server, or unmounts: takes a permit
    /// for its whole body.
    Slow,
}

/// The lane of a request. A hook query is not a `Request` and is always
/// fast.
#[must_use]
pub const fn lane(request: &Request) -> Lane {
    match request {
        Request::Hello
        | Request::List
        | Request::Health(_)
        | Request::Stats
        | Request::Shutdown => Lane::Fast,
        Request::Create(_) => Lane::SlowWhenCold,
        Request::Remove(_)
        | Request::Fork(_)
        | Request::Attach(_)
        | Request::Detach
        | Request::Prefetch(_)
        | Request::Doctor => Lane::Slow,
    }
}

/// The slow lane: a counting gate with a bounded queue.
#[derive(Debug)]
pub struct SlowLane {
    state: Mutex<(usize, usize)>,
    freed: Condvar,
    running: usize,
    queued: usize,
}

/// A permit of the slow lane, returned when dropped.
#[derive(Debug)]
pub struct SlowPermit<'a> {
    lane: &'a SlowLane,
}

impl SlowLane {
    /// A lane that lets `running` parts run and `queued` wait.
    #[must_use]
    pub fn new(running: usize, queued: usize) -> SlowLane {
        SlowLane { state: Mutex::new((0, 0)), freed: Condvar::new(), running, queued }
    }

    /// Take a permit, waiting until `deadline` at most. Fails at once
    /// with [`AgentError::Overloaded`] when the queue is full, and at the
    /// deadline when no permit came free.
    pub fn enter(&self, deadline: Instant) -> Result<SlowPermit<'_>, AgentError> {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.0 >= self.running && state.1 >= self.queued {
            return Err(AgentError::Overloaded { running: state.0, queued: state.1 });
        }
        state.1 += 1;
        while state.0 >= self.running {
            let left = deadline.saturating_duration_since(Instant::now());
            if left == Duration::ZERO {
                state.1 -= 1;
                return Err(AgentError::Overloaded { running: state.0, queued: state.1 });
            }
            state = self
                .freed
                .wait_timeout(state, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        state.1 -= 1;
        state.0 += 1;
        Ok(SlowPermit { lane: self })
    }
}

impl Drop for SlowPermit<'_> {
    fn drop(&mut self) {
        let mut state = self.lane.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.0 -= 1;
        self.lane.freed.notify_one();
    }
}

/// The mode of the socket file: every user may connect, and the peer
/// credentials decide what a connection may ask.
const SOCKET_MODE: u32 = 0o666;

/// How long a connection may take to send a frame or to take a reply.
/// It is the hook's own bound: a peer that sends nothing holds its
/// thread no longer than a hook would wait.
const FRAME_TIMEOUT: Duration = HOOK_TIMEOUT;

/// How long `serve` waits, after a shutdown, for the requests in flight.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> AgentError {
    let path = path.display().to_string();
    move |source| AgentError::Io { op, path, source }
}

/// Bind the socket at the path in the agent's configuration, replacing a
/// stale socket file left by a dead agent (the node state lock proves it
/// is dead).
pub fn bind(agent: &Agent) -> Result<UnixListener, AgentError> {
    let path = agent.deps().config.run_layout().agent_socket();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io_error("create", parent))?;
    }
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error("remove", &path)(error)),
    }
    let listener = UnixListener::bind(&path).map_err(io_error("bind", &path))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(SOCKET_MODE))
        .map_err(io_error("set the mode of", &path))?;
    Ok(listener)
}

/// Wake the accept thread of the agent that listens at `socket`, so that
/// it sees a shutdown: one connection that sends nothing.
pub fn wake(socket: &Path) {
    let _ = UnixStream::connect(socket);
}

/// One more of something for as long as this lives, also when its
/// thread unwinds: a connection thread, or a request in flight.
struct Counted(Arc<AtomicUsize>);

impl Counted {
    fn one_more(count: &Arc<AtomicUsize>) -> Counted {
        count.fetch_add(1, Ordering::SeqCst);
        Counted(Arc::clone(count))
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Accept and serve connections until `agent` is asked to shut down.
/// Returns when the accept loop has stopped and the requests that were
/// in flight have been answered, or after a bound. A connection that is
/// between two requests is not waited for: it ends with the process.
pub fn serve(agent: &Arc<Agent>, listener: &UnixListener) -> Result<(), AgentError> {
    let socket: PathBuf = listener
        .local_addr()
        .ok()
        .and_then(|address| address.as_pathname().map(Path::to_path_buf))
        .unwrap_or_else(|| agent.deps().config.run_layout().agent_socket());
    let running = Arc::new(AtomicUsize::new(0));
    let in_flight = Arc::new(AtomicUsize::new(0));
    while !agent.is_shutting_down() {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(io_error("accept on", &socket)(error)),
        };
        if agent.is_shutting_down() {
            break;
        }
        // Beyond the bound a connection is closed at once: a hook then
        // exits non-zero and git scans.
        if running.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
            agent.deps().counters.inc(Counter::AgentOverloaded);
            continue;
        }
        let guard = Counted::one_more(&running);
        let (agent, socket, in_flight) =
            (Arc::clone(agent), socket.clone(), Arc::clone(&in_flight));
        // A thread that cannot be started drops the stream and the
        // guard with its closure.
        let _ = std::thread::Builder::new().name("hr-conn".to_owned()).spawn(move || {
            let _running = guard;
            connection(&agent, stream, &socket, &in_flight);
        });
    }
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    while in_flight.load(Ordering::SeqCst) != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

/// Serve one connection: per frame, one request and one reply.
fn connection(agent: &Agent, mut stream: UnixStream, socket: &Path, in_flight: &Arc<AtomicUsize>) {
    let Ok(peer) = crate::sys::peer_credentials(&stream) else { return };
    if stream.set_read_timeout(Some(FRAME_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(FRAME_TIMEOUT)).is_err()
    {
        return;
    }
    let invalid = |message: String| ErrorInfo {
        kind: ErrorKind::Invalid,
        code: "control.request".to_owned(),
        message,
    };
    let mut payload = Vec::new();
    // A read that fails, times out or finds the peer gone ends the
    // connection; so does a reply that cannot be written.
    while let Ok(Some(kind)) = frame::read_frame(&mut stream, &mut payload) {
        let _request = Counted::one_more(in_flight);
        let (reply_kind, reply) = match kind {
            FrameKind::FsmonitorQuery => {
                let answered = FsmonitorQuery::decode(&payload)
                    .map_err(|error| invalid(error.to_string()))
                    .and_then(|query| {
                        agent.fsmonitor(query.worktree, query.hook_version, query.token, peer)
                    });
                (FrameKind::FsmonitorAnswer, answered)
            }
            FrameKind::Call => {
                let answered = serde_json::from_slice::<Request>(&payload)
                    .map_err(|error| invalid(error.to_string()))
                    .and_then(|request| agent.handle(&request, peer))
                    .and_then(|reply| {
                        serde_json::to_vec(&reply).map_err(|error| ErrorInfo {
                            kind: ErrorKind::Internal,
                            code: "control.reply".to_owned(),
                            message: error.to_string(),
                        })
                    });
                (FrameKind::Result, answered)
            }
            other => (FrameKind::Error, Err(invalid(format!("unexpected frame {other:?}")))),
        };
        let written = match reply {
            Ok(bytes) => frame::write_frame(&mut stream, reply_kind, &bytes),
            Err(info) => {
                frame::write_frame(&mut stream, FrameKind::Error, &frame::encode_error(&info))
            }
        };
        if kind == FrameKind::Call {
            // The caller has its answer: what is left of a removal is
            // done here until a reap worker exists.
            agent.after_reply();
            if agent.is_shutting_down() {
                wake(socket);
            }
        }
        if written.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use hr_api::control::{CreateRequest, RemoveRequest, WorktreeRef};
    use hr_common::error::{Classify, ErrorKind};

    use super::*;

    #[test]
    fn slow_requests_cannot_take_the_threads_a_hook_needs() {
        assert_eq!(HOOK_RESERVE, 128);
        let create = Request::Create(CreateRequest {
            base: "refs/heads/main".into(),
            branch: None,
            name: None,
            link: None,
        });
        let remove = Request::Remove(RemoveRequest {
            worktree: WorktreeRef::Name("x".into()),
            force: false,
        });
        assert_eq!(lane(&create), Lane::SlowWhenCold);
        assert_eq!(lane(&remove), Lane::Slow);
        assert_eq!(lane(&Request::Stats), Lane::Fast);
    }

    #[test]
    fn the_slow_lane_bounds_what_runs_and_what_waits() {
        let lane = SlowLane::new(2, 1);
        let soon = || Instant::now() + Duration::from_millis(20);
        let first = lane.enter(soon()).unwrap();
        let second = lane.enter(soon()).unwrap();
        // The third waits out its bound: nothing came free.
        let waited = lane.enter(soon()).unwrap_err();
        assert_eq!((waited.kind(), waited.code()), (ErrorKind::Unavailable, "agent.overloaded"));
        // With the queue taken, one more is refused at once.
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| lane.enter(Instant::now() + Duration::from_secs(5)));
            while lane.state.lock().unwrap().1 == 0 {
                std::thread::yield_now();
            }
            let refused = lane.enter(Instant::now() + Duration::from_secs(5)).unwrap_err();
            assert!(matches!(refused, AgentError::Overloaded { running: 2, queued: 1 }));
            // A permit that is returned goes to the one that waits.
            drop(first);
            assert!(waiter.join().unwrap().is_ok());
        });
        drop(second);
        assert!(lane.enter(soon()).is_ok());
    }
}
