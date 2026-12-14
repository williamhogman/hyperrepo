//! The snapfs control socket.
//!
//! `<run>/snapfs.sock`, mode 0600: only the agent connects. One thread
//! accepts; each connection is served on a thread of its own
//! (`hr_api::control::serve_connection`), because `EnsureSnapshot` and
//! `PrefetchBlobs` block for as long as their fetch. Frames and JSON are
//! those of `hr_common::frame` and `hr_api::snapfs`.
//!
//! This module also holds the pins (`hr_api::snapfs`, "Pins"): the one
//! piece of liveness the agent's records cannot state.
//!
//! ## What each request does
//!
//! | Request | Answer |
//! | --- | --- |
//! | `Hello` | The versions, the session generation and the INIT flags. |
//! | `EnsureSnapshot` | A pin on the commit, then `Fetcher::ensure_snapshot` (no request when the trees are on the node, at most two otherwise), then the node table's snapshot entry: the directory `<view>/<commit>` answers its next LOOKUP. The reply carries a pin that lasts `snapfs.pin_ttl_ms` from the reply. A view of another contract version is `unsupported`. |
//! | `Unpin` | Releases a pin; unknown and expired pins are ignored. |
//! | `PrefetchBlobs` | `Fetcher::prefetch_blobs`, bounded by [`PREFETCH_BOUND`]. |
//! | `Stats` | Every counter of this process by name and the derived `snapfs.roundtrips`; the holder's counters through its `Counters` packet; the gauges. |
//! | `Drain` | Marks the process as draining and answers; the daemon does the rest once the reply is written (`crate::daemon`, "Drain"). |
//! | `Collect` | `not_implemented`: hr-store has no operation that drops what a live set does not reach (milestone M4). |
//!
//! Every request ends with one `control.request` event that names it.
//! While the process drains, every request is refused with
//! `unavailable` and code `snapfs.draining`.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hr_api::control::ProcessCounters;
use hr_api::event::{Event, EventError, Outcome, op};
use hr_api::snapfs::{EnsureSnapshot, MAX_PIN, SnapfsReply, SnapfsRequest};
use hr_common::error::ErrorKind;
use hr_common::{Counter, ErrorInfo};
use hr_core::Oid;
use hr_fetch::Fetcher;
use hr_fuse::FuseError;
use hr_fuse::holder::RequestAge;

use crate::Snapfs;

/// This process, as events and statistics name it.
pub const PROCESS: &str = "snapfs";

/// The holder, as statistics name it.
pub const HOLDER_PROCESS: &str = "hr-holder";

/// The bound of one `PrefetchBlobs` call. The request carries none: a
/// prefetch is background work of the agent's ref watch, and what bounds
/// it in practice is the fetcher's limit on the calls of one segment
/// transfer. This is the backstop for a server that sends for ever.
pub const PREFETCH_BOUND: Duration = Duration::from_secs(30 * 60);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every update under these locks is one insert, remove or
    // assignment: a panic of one holder leaves nothing half written.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The pins of in-flight work: commits that must stay live although no
/// record or pinned ref names them yet.
///
/// A pin is taken by every `EnsureSnapshot`, released by `Unpin`, and
/// runs out by itself. While a collection runs, every commit that is or
/// was pinned since it began stays live for it: a pin released a moment
/// ago belongs to a commit whose record the collection's list, taken
/// earlier, cannot hold.
#[derive(Debug, Default)]
pub struct Pins {
    state: Mutex<PinState>,
}

#[derive(Debug, Default)]
struct PinState {
    next: u64,
    held: BTreeMap<u64, (Oid, Instant)>,
    /// While a collection runs: every commit pinned since it began.
    collecting: Option<BTreeSet<Oid>>,
}

impl Pins {
    /// No pins.
    #[must_use]
    pub fn new() -> Pins {
        Pins::default()
    }

    fn with<T>(&self, action: impl FnOnce(&mut PinState) -> T) -> T {
        action(&mut lock(&self.state))
    }

    /// Pin a commit until `now + ttl`. Returns the pin's id, never 0.
    pub fn pin(&self, commit: Oid, now: Instant, ttl: Duration) -> u64 {
        self.with(|state| {
            state.next = state.next % MAX_PIN + 1;
            let id = state.next;
            state.held.insert(id, (commit, now + ttl));
            if let Some(since) = &mut state.collecting {
                since.insert(commit);
            }
            id
        })
    }

    /// Release a pin. Unknown and expired pins are ignored.
    pub fn unpin(&self, pin: u64) {
        self.with(|state| {
            state.held.remove(&pin);
        });
    }

    /// A collection begins at `now`: from here until
    /// [`Pins::end_collection`], [`Pins::live`] also returns every commit
    /// whose pin was released or ran out meanwhile.
    pub fn begin_collection(&self, now: Instant) {
        self.with(|state| {
            state.held.retain(|_, (_, expiry)| *expiry > now);
            state.collecting = Some(state.held.values().map(|(commit, _)| *commit).collect());
        });
    }

    /// The collection ended.
    pub fn end_collection(&self) {
        self.with(|state| state.collecting = None);
    }

    /// The commits pins keep live at `now`. A collection reads this
    /// before each drop.
    #[must_use]
    pub fn live(&self, now: Instant) -> Vec<Oid> {
        self.with(|state| {
            let mut live: BTreeSet<Oid> = state
                .held
                .values()
                .filter(|(_, expiry)| *expiry > now)
                .map(|(commit, _)| *commit)
                .collect();
            if let Some(since) = &state.collecting {
                live.extend(since);
            }
            live.into_iter().collect()
        })
    }

    /// Number of pins held at `now`: the gauge `snapfs.pins`.
    #[must_use]
    pub fn len(&self, now: Instant) -> usize {
        self.with(|state| state.held.values().filter(|(_, expiry)| *expiry > now).count())
    }
}

/// The holder, as the control socket and a drain reach it. The daemon
/// implements it over the handover connection (`crate::daemon`); tests
/// record what it is told.
pub trait HolderLink: Send + Sync {
    /// The holder's counters by name, or `None` when the holder did not
    /// answer within its bound. Statistics then report the holder as
    /// down, which fails every budget that reads its counters.
    fn counters(&self) -> Option<Vec<(String, u64)>>;

    /// Tell the holder that a planned restart follows: the ages of the
    /// requests this snapfs leaves unanswered, in as many `Ages` packets
    /// as they need, then `Release`.
    fn release(&self, ages: &[RequestAge]) -> Result<(), FuseError>;
}

/// What the control socket acts on.
pub struct ControlState {
    /// The file system core.
    pub fs: Arc<Snapfs>,
    /// The fetcher: the store's only writer.
    pub fetcher: Arc<Fetcher>,
    /// The session generation from the holder's handover.
    pub session: u64,
    /// The pins of in-flight work.
    pub pins: Pins,
    /// The holder.
    pub holder: Arc<dyn HolderLink>,
    /// Set by `Drain` or by the daemon on SIGTERM; never cleared.
    draining: AtomicBool,
    /// The store upkeep that follows a closure delta, when one runs.
    upkeep: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for ControlState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlState")
            .field("session", &self.session)
            .field("draining", &self.is_draining())
            .finish_non_exhaustive()
    }
}

impl ControlState {
    /// The state of a process that serves `fs` for `session`, with no
    /// pin held.
    #[must_use]
    pub fn new(
        fs: Arc<Snapfs>,
        fetcher: Arc<Fetcher>,
        session: u64,
        holder: Arc<dyn HolderLink>,
    ) -> ControlState {
        ControlState {
            fs,
            fetcher,
            session,
            pins: Pins::new(),
            holder,
            draining: AtomicBool::new(false),
            upkeep: Mutex::new(None),
        }
    }

    /// Refuse every control call from now on. Returns whether this call
    /// began the drain: a drain begins once.
    pub fn begin_drain(&self) -> bool {
        !self.draining.swap(true, Ordering::AcqRel)
    }

    /// Whether the process is draining.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Wait for the store upkeep that an `EnsureSnapshot` started, if
    /// one runs. A test calls this before it takes the stores away; the
    /// daemon never does: a drain does not wait for upkeep, and the
    /// store's files are whole at every moment.
    pub fn quiesce(&self) {
        let running = lock(&self.upkeep).take();
        if let Some(running) = running {
            // A panic in the upkeep thread has printed itself.
            let _ = running.join();
        }
    }

    /// Merge the young tree runs off the request path: a closure delta
    /// leaves one run, and `Fetcher::ensure_snapshot` does not merge
    /// inside the call a create waits for. One upkeep at a time; a
    /// second closure delta while one runs is merged by the next.
    fn start_upkeep(&self) {
        let mut upkeep = lock(&self.upkeep);
        if upkeep.as_ref().is_some_and(|running| !running.is_finished()) {
            return;
        }
        let fetcher = Arc::clone(&self.fetcher);
        let spawned = std::thread::Builder::new().name("snapfs-upkeep".into()).spawn(move || {
            if let Err(error) = fetcher.maintain() {
                eprintln!("snapfs: store upkeep failed: {error}");
            }
        });
        // No thread, no upkeep: the fetcher's own workers still merge
        // once enough segments wait.
        *upkeep = spawned.ok();
    }
}

fn refused(kind: ErrorKind, code: &str, message: String) -> ErrorInfo {
    ErrorInfo { kind, code: code.to_owned(), message }
}

fn unix_ns() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(now.as_nanos()).unwrap_or(u64::MAX)
}

/// The name of a request in its `control.request` event: the `op` tag
/// of its JSON form.
fn request_name(request: &SnapfsRequest) -> &'static str {
    match request {
        SnapfsRequest::Hello => "hello",
        SnapfsRequest::EnsureSnapshot(_) => "ensure_snapshot",
        SnapfsRequest::Unpin { .. } => "unpin",
        SnapfsRequest::PrefetchBlobs { .. } => "prefetch_blobs",
        SnapfsRequest::Collect { .. } => "collect",
        SnapfsRequest::Stats => "stats",
        SnapfsRequest::Drain => "drain",
    }
}

/// Answer one request. An `Err` goes out as an `Error` frame. The
/// module documentation says what each request does.
pub fn handle(state: &ControlState, request: &SnapfsRequest) -> Result<SnapfsReply, ErrorInfo> {
    let started = Instant::now();
    let result = if state.is_draining() {
        Err(refused(
            ErrorKind::Unavailable,
            "snapfs.draining",
            "snapfs is draining for a restart; ask again when it is back".to_owned(),
        ))
    } else {
        answer(state, request)
    };
    let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    let mut event = Event::ok(PROCESS, op::CONTROL_REQUEST, unix_ns(), elapsed);
    event.fields.insert("request".into(), request_name(request).into());
    match request {
        SnapfsRequest::EnsureSnapshot(EnsureSnapshot { commit, .. })
        | SnapfsRequest::PrefetchBlobs { commit } => event.commit = Some(commit.to_string()),
        _ => {}
    }
    let mut added = |counter: Counter, amount: u64| {
        if amount > 0 {
            event.counters.insert(counter.name().to_owned(), amount);
        }
    };
    match &result {
        Ok(SnapfsReply::Snapshot { net_requests, trees_fetched, .. }) => {
            added(Counter::FetchRequests, *net_requests);
            added(Counter::FetchTrees, *trees_fetched);
        }
        Ok(SnapfsReply::Prefetched { net_requests, blobs_fetched, wire_bytes }) => {
            added(Counter::FetchRequests, *net_requests);
            added(Counter::FetchBlobs, *blobs_fetched);
            added(Counter::FetchSegmentWireBytes, *wire_bytes);
        }
        Ok(_) => {}
        Err(info) => {
            event.outcome = Outcome::Error;
            event.error = Some(EventError::from(info));
        }
    }
    state.fs.deps().events.emit(&event);
    result
}

fn answer(state: &ControlState, request: &SnapfsRequest) -> Result<SnapfsReply, ErrorInfo> {
    match request {
        SnapfsRequest::Hello => {
            let negotiated = state.fs.negotiated();
            Ok(SnapfsReply::Hello {
                api_version: hr_api::control::CONTROL_API_VERSION,
                session: state.session,
                store_format: hr_store::FORMAT_VERSION,
                fuse_minor: negotiated.minor,
                fuse_flags: negotiated.flags,
            })
        }
        SnapfsRequest::EnsureSnapshot(request) => ensure_snapshot(state, request),
        SnapfsRequest::Unpin { pin } => {
            state.pins.unpin(*pin);
            Ok(SnapfsReply::Done)
        }
        SnapfsRequest::PrefetchBlobs { commit } => {
            let deadline = Instant::now() + PREFETCH_BOUND;
            let report =
                state.fetcher.prefetch_blobs(commit, deadline).map_err(|e| ErrorInfo::of(&e))?;
            Ok(SnapfsReply::Prefetched {
                net_requests: report.net_requests,
                blobs_fetched: report.blobs_fetched,
                wire_bytes: report.wire_bytes,
            })
        }
        SnapfsRequest::Collect { .. } => Err(refused(
            ErrorKind::NotImplemented,
            "snapfs.collect.not_implemented",
            "the node store cannot yet drop what no live commit reaches (milestone M4)".to_owned(),
        )),
        SnapfsRequest::Stats => Ok(stats(state)),
        SnapfsRequest::Drain => {
            state.begin_drain();
            Ok(SnapfsReply::Done)
        }
    }
}

/// `EnsureSnapshot`. The commit is pinned before the first tree is asked
/// for, not after the last arrived: between the end of the closure delta
/// (when `Fetcher::roots_in_use` stops naming the commit) and a pin
/// taken afterwards, a collection would see nothing that keeps it.
fn ensure_snapshot(
    state: &ControlState,
    request: &EnsureSnapshot,
) -> Result<SnapfsReply, ErrorInfo> {
    if !state.fs.serves(request.view) {
        let why = if request.view.contract == hr_core::STAT_CONTRACT_VERSION {
            format!(
                "view {} is of an owner that does not exist in the user namespace of this \
                 snapfs",
                request.view
            )
        } else {
            format!(
                "view {} is of stat contract {}; this snapfs serves contract {}",
                request.view,
                request.view.contract,
                hr_core::STAT_CONTRACT_VERSION
            )
        };
        return Err(refused(ErrorKind::Unsupported, "snapfs.view_unsupported", why));
    }
    let now = Instant::now();
    let ttl = Duration::from_millis(state.fs.config().pin_ttl_ms);
    let bound = Duration::from_millis(request.timeout_ms);
    // A bound no clock can hold is a day: a call still ends.
    let deadline = now.checked_add(bound).unwrap_or(now + Duration::from_secs(86_400));
    let guard = state.pins.pin(request.commit, now, deadline.saturating_duration_since(now) + ttl);
    let made = state
        .fetcher
        .ensure_snapshot(&request.commit, request.root_tree.as_ref(), deadline)
        .map_err(|error| ErrorInfo::of(&error))
        .and_then(|ready| {
            let nodes = &state.fs.deps().nodes;
            nodes
                .snapshot(request.view, &request.commit, &ready.root_tree)
                .map(|_| ready)
                .map_err(|error| ErrorInfo::of(&error))
        });
    let ready = match made {
        Ok(ready) => ready,
        Err(info) => {
            state.pins.unpin(guard);
            return Err(info);
        }
    };
    // The pin the caller gets lasts its time to live from the answer,
    // however long the fetch took.
    let pin = state.pins.pin(request.commit, Instant::now(), ttl);
    state.pins.unpin(guard);
    if ready.trees_fetched > 0 {
        state.start_upkeep();
    }
    Ok(SnapfsReply::Snapshot {
        root_tree: ready.root_tree,
        net_requests: ready.net_requests,
        trees_fetched: ready.trees_fetched,
        pin,
    })
}

fn stats(state: &ControlState) -> SnapfsReply {
    let deps = state.fs.deps();
    let mut own: BTreeMap<String, u64> = deps
        .counters
        .snapshot()
        .into_iter()
        .map(|(counter, value)| (counter.name().to_owned(), value))
        .collect();
    own.insert(Counter::SNAPFS_ROUNDTRIPS_NAME.to_owned(), deps.counters.snapfs_roundtrips());
    let holder = state.holder.counters();
    let processes = vec![
        ProcessCounters { process: PROCESS.to_owned(), up: true, counters: own },
        ProcessCounters {
            process: HOLDER_PROCESS.to_owned(),
            up: holder.is_some(),
            counters: holder.unwrap_or_default().into_iter().collect(),
        },
    ];
    let (trees, blobs) = (deps.trees.stats(), deps.blobs.stats());
    let gauges = [
        ("store.bytes", trees.bytes + blobs.file_bytes),
        ("store.trees", trees.records),
        ("store.blobs", blobs.frames),
        ("snapfs.nodes", deps.nodes.len()),
        ("snapfs.nodes.dead", deps.nodes.dead()),
        ("snapfs.nodes.table_bytes", deps.nodes.table_bytes()),
        ("snapfs.nodes.reserve_bytes", deps.nodes.reserve_bytes()),
        ("snapfs.pins", state.pins.len(Instant::now()) as u64),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect();
    SnapfsReply::Stats { processes, gauges }
}

/// The control socket, served.
///
/// One accept thread; one thread per connection. A connection that
/// carried a `Drain` closes after its reply, and the server then calls
/// its `drained` hook once: the reply is on its way before anything that
/// follows a drain begins.
pub struct ControlServer {
    shared: Arc<ServerShared>,
    accept: Mutex<Option<JoinHandle<()>>>,
}

struct ServerShared {
    state: Arc<ControlState>,
    listener: UnixListener,
    closed: AtomicBool,
    /// The read halves of the connections that are open, by a serial
    /// number: what [`ControlServer::finish`] shuts.
    connections: Mutex<BTreeMap<u64, UnixStream>>,
    ended: Condvar,
    drained: Box<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for ControlServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlServer")
            .field("connections", &lock(&self.shared.connections).len())
            .finish_non_exhaustive()
    }
}

impl ControlServer {
    /// Serve `listener` with `state`. `drained` is called once, on a
    /// connection thread, after the reply to a `Drain` was written.
    pub fn start(
        listener: UnixListener,
        state: Arc<ControlState>,
        drained: Box<dyn Fn() + Send + Sync>,
    ) -> io::Result<ControlServer> {
        let shared = Arc::new(ServerShared {
            state,
            listener,
            closed: AtomicBool::new(false),
            connections: Mutex::default(),
            ended: Condvar::new(),
            drained,
        });
        let accept = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("snapfs-control".into())
                .spawn(move || accept_loop(&shared))?
        };
        Ok(ControlServer { shared, accept: Mutex::new(Some(accept)) })
    }

    /// The state the server answers from.
    #[must_use]
    pub fn state(&self) -> &Arc<ControlState> {
        &self.shared.state
    }

    /// Stop accepting, let every connection finish the request it is in
    /// and wait for the connections to end, at most `bound`. Returns the
    /// number of connections that were still in a request at the bound.
    ///
    /// A connection is told by the end of its input: its read half is
    /// shut, so the request it is in is answered, and the read that
    /// follows the reply ends the connection.
    pub fn finish(&self, bound: Duration) -> usize {
        let shared = &self.shared;
        if !shared.closed.swap(true, Ordering::AcqRel) {
            // The accept thread sits in `accept`: one connection wakes
            // it, and it then sees the flag. A socket file that is gone
            // leaves the thread where it is, to end with the process.
            let address = shared.listener.local_addr().ok();
            let woken = address
                .as_ref()
                .and_then(|address| address.as_pathname())
                .is_some_and(|path| UnixStream::connect(path).is_ok());
            if !woken {
                lock(&self.accept).take();
            }
        }
        let deadline = Instant::now() + bound;
        let mut connections = lock(&shared.connections);
        for stream in connections.values() {
            let _ = stream.shutdown(Shutdown::Read);
        }
        while !connections.is_empty() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
            connections = shared
                .ended
                .wait_timeout(connections, left)
                .map_or_else(|poisoned| poisoned.into_inner().0, |(guard, _)| guard);
        }
        let left = connections.len();
        drop(connections);
        if left == 0
            && let Some(accept) = lock(&self.accept).take()
        {
            let _ = accept.join();
        }
        left
    }
}

fn accept_loop(shared: &Arc<ServerShared>) {
    let mut serial = 0u64;
    loop {
        let accepted = shared.listener.accept();
        if shared.closed.load(Ordering::Acquire) {
            return;
        }
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                // Out of descriptors, most likely: the agent tries again.
                eprintln!("snapfs: accept on the control socket: {error}");
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        serial += 1;
        let id = serial;
        let Ok(reader) = stream.try_clone() else { continue };
        lock(&shared.connections).insert(id, reader);
        let connection = {
            let shared = Arc::clone(shared);
            std::thread::Builder::new()
                .name("snapfs-control-conn".into())
                .spawn(move || serve_one(&shared, id, stream))
        };
        if let Err(error) = connection {
            eprintln!("snapfs: no thread for a control connection: {error}");
            lock(&shared.connections).remove(&id);
            shared.ended.notify_all();
        }
    }
}

fn serve_one(shared: &ServerShared, id: u64, mut stream: UnixStream) {
    let reader = stream.try_clone();
    let mut drained = false;
    let served = hr_api::control::serve_connection::<SnapfsRequest, SnapfsReply>(
        &mut stream,
        &mut |request| {
            let reply = handle(&shared.state, &request);
            if request == SnapfsRequest::Drain && reply.is_ok() {
                drained = true;
                // The reply is still written: only the input ends, so
                // that the read after the reply ends the connection.
                if let Ok(reader) = &reader {
                    let _ = reader.shutdown(Shutdown::Read);
                }
            }
            reply
        },
    );
    // A peer that went away in the middle of a frame is its own
    // business; nothing was half done on its behalf.
    drop(served);
    lock(&shared.connections).remove(&id);
    shared.ended.notify_all();
    if drained {
        (shared.drained)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(byte: u8) -> Oid {
        Oid::from_bytes([byte; 20])
    }

    #[test]
    fn a_pin_lasts_until_it_is_released_or_runs_out() {
        let pins = Pins::new();
        let now = Instant::now();
        let ttl = Duration::from_secs(60);
        let first = pins.pin(commit(1), now, ttl);
        let second = pins.pin(commit(2), now, ttl);
        assert!(first != 0 && first != second);
        assert_eq!(pins.live(now), [commit(1), commit(2)]);
        pins.unpin(first);
        pins.unpin(first);
        assert_eq!(pins.live(now), [commit(2)]);
        // A dead agent leaks nothing.
        assert!(pins.live(now + ttl).is_empty());
        assert_eq!((pins.len(now), pins.len(now + ttl)), (1, 0));
    }

    #[test]
    fn a_collection_keeps_what_was_pinned_while_it_ran() {
        let pins = Pins::new();
        let now = Instant::now();
        let ttl = Duration::from_secs(60);
        let before = pins.pin(commit(1), now, ttl);
        pins.begin_collection(now);
        // A create at a commit that is not live yet pins it, writes its
        // record and releases the pin, all while the collection runs
        // with a list of live commits taken before the create began.
        let during = pins.pin(commit(2), now, ttl);
        pins.unpin(during);
        pins.unpin(before);
        assert_eq!(pins.live(now), [commit(1), commit(2)]);
        pins.end_collection();
        // The next collection sees them through the agent's records.
        assert!(pins.live(now).is_empty());
    }

    #[test]
    fn every_request_has_the_name_of_its_wire_tag() {
        let requests = [
            SnapfsRequest::Hello,
            SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
                view: hr_common::View { contract: 1, uid: 0, gid: 0 },
                commit: commit(1),
                root_tree: None,
                timeout_ms: 1,
            }),
            SnapfsRequest::Unpin { pin: 1 },
            SnapfsRequest::PrefetchBlobs { commit: commit(1) },
            SnapfsRequest::Collect { live: Vec::new() },
            SnapfsRequest::Stats,
            SnapfsRequest::Drain,
        ];
        for request in requests {
            let json = serde_json::to_string(&request).unwrap();
            assert!(json.starts_with(&format!(r#"{{"op":"{}""#, request_name(&request))), "{json}");
        }
    }
}
