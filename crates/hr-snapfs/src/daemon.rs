//! Start, serve, drain.
//!
//! ## Start (Linux)
//!
//! 1. Load the configuration; open the event log.
//! 2. Check `store/VERSION` ([`check_store_version`]) and open the node
//!    store for writing: `TreeStore::open`, `BlobStore::open`,
//!    `Roots::open`. The store's lock makes a second snapfs fail here.
//! 3. Connect to `<run>/holder.sock` and receive the handover
//!    (`hr_fuse::holder`): `Hello` with the node table memfd and one FUSE
//!    descriptor per thread, the kept FORGET messages, the ages of the
//!    requests the holder has parked, `HandoverEnd`. A holder that is
//!    not running is an error; snapfs never mounts.
//! 4. Map the node table (its size from the memfd, its reservation from
//!    `Hello`), open it for the session and restore the collisions
//!    table.
//! 5. Build the fetcher over the upstream and the core over the stores,
//!    the table and the adapters; apply the FORGET messages
//!    ([`apply_forgets`]); `Snapfs::seed_ages`. The park timeout and the
//!    thread count are the holder's: they belong to the session, and a
//!    configuration that changed since the holder started does not
//!    change them.
//! 6. Write `FUSE_NOTIFY_RESEND` once, on any descriptor, and send
//!    `Serving`. The kernel now sends again every request the holder had
//!    read and not answered; no request crossed the socket.
//! 7. Start one request thread per descriptor (`crate::core::serve`),
//!    each answering on its own descriptor, and the control socket.
//! 8. Emit `snapfs.start` and print one line on standard error:
//!    `snapfs: session <16 hex> serves on <n> threads, control at <path>`.
//!
//! Threads: `threads` request threads (plain, blocking in `read(2)`),
//! the fetcher's planner and workers, two runtime threads inside the
//! gRPC upstream, one control accept thread and one thread per control
//! connection, the event writer, a store upkeep thread while a closure
//! delta is being merged, and the thread that called [`run`], which
//! waits in `poll(2)` for a signal, a packet of the holder or the end of
//! a request thread. No request thread ever waits for the network.
//!
//! ## Drain (`SnapfsRequest::Drain`, or SIGTERM or SIGINT)
//!
//! A planned restart gives no reader an error and loses no request:
//!
//! 1. Answer `Drain`; refuse every further control call with
//!    `unavailable`.
//! 2. Take `Snapfs::parked_ages`, then `Fetcher::shutdown`: every parked
//!    READ is abandoned, which writes nothing ([`drain`]).
//! 3. Send the holder the ages, then `Release`.
//! 4. Let each control connection finish the request it is in, for at
//!    most [`CONTROL_DRAIN_BOUND`]; close the event log and exit the
//!    process.
//!
//! Request threads are neither stopped nor joined: a thread blocked in
//! `read(2)` cannot be woken, and one may read a request at any moment
//! up to the exit. That is safe because the holder acts on the closed
//! connection, not on `Release`: after the process is gone it writes the
//! resend notification, which returns to the queue every request this
//! snapfs read and did not answer, the abandoned READs included. The
//! next snapfs bounds each from the age the holder kept. For the same
//! reason this process never closes the connection itself: the kernel
//! closes it when the last thread is gone. Closed a moment earlier, the
//! holder's resend would hand requests to request threads that are
//! about to die, and those requests would wait for the resend after
//! that [seen on Linux 7.0.0-15: a READ left by a drain was read again
//! by the leaving process and never failed at its bound]. A READ that
//! parks after step 2 took the ages is abandoned like the others and is
//! not among them: the holder first sees it at its resend, as after a
//! crash.
//!
//! Transfers in flight are not waited for: a batch that still ends is
//! verified and stored, and one the exit cuts is fetched again. The
//! store's files are whole at every moment.
//!
//! A crash is the same without steps 1 to 4: the holder then first sees
//! each READ at its resend (`hr_fuse::holder`, "The bound across hops").
//!
//! ## The end of the session
//!
//! snapfs has no session of its own. When the holder's connection
//! closes, or every request thread has ended because the mount is gone,
//! [`run`] fails with [`DaemonError::SessionGone`]: the service manager
//! starts snapfs again, and it attaches to whatever holder is there
//! then. A planned stop of a node drains snapfs before it stops the
//! holder, so this is never the planned path.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hr_api::Config;
use hr_api::event::{Event, EventSink, JsonLinesSink};
use hr_common::durable::{Durability, DurableError, write_atomic};
use hr_common::error::{Classify, ErrorKind};
use hr_common::layout::NodeLayout;
use hr_common::{Counter, Counters};
use hr_fetch::{FetchStores, Fetcher, Roots, Upstream, UpstreamError};
use hr_fuse::transport::{ThreadBuffers, Transport};
use hr_fuse::{FuseError, abi};
use hr_store::{BlobStore, StoreError, TreeStore};

use crate::control::HolderLink;
use crate::core::Handled;
use crate::{Snapfs, SnapfsError};

/// How long a drain waits for the control connections to finish the
/// request each is in. The fetcher is shut down before the wait, so a
/// call that waited for it has its answer; what can still run is a
/// transfer on a caller's thread, which the exit cuts.
pub const CONTROL_DRAIN_BOUND: Duration = Duration::from_secs(1);

/// How long statistics wait for the holder's counters before they
/// report the holder as down.
pub const HOLDER_ANSWER_BOUND: Duration = Duration::from_secs(2);

/// Why the daemon could not start or stopped.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// The holder is not running, or refused the connection.
    #[error("no holder at {socket}: {detail}")]
    NoHolder {
        /// The holder socket.
        socket: String,
        /// What failed.
        detail: String,
    },
    /// The store on disk is of another format version.
    #[error("node store format {found} is not the format {supported} this build writes")]
    StoreFormat {
        /// Version on disk.
        found: u32,
        /// Version of this build.
        supported: u32,
    },
    /// The store holds data and no `VERSION` file, or one that does not
    /// read as a version: it is refused, not guessed at.
    #[error("{path} does not state the store's format: {detail}", path = path.display())]
    StoreVersion {
        /// The `VERSION` file.
        path: PathBuf,
        /// What is wrong.
        detail: String,
    },
    /// The node store could not be opened.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A durable file of the node (`VERSION`, the roots file) failed.
    #[error(transparent)]
    Durable(#[from] DurableError),
    /// The node table or the core refused the session.
    #[error(transparent)]
    Snapfs(#[from] SnapfsError),
    /// The session layer failed.
    #[error(transparent)]
    Fuse(#[from] FuseError),
    /// The upstream could not be set up.
    #[error(transparent)]
    Upstream(#[from] UpstreamError),
    /// A file or socket of the daemon itself failed.
    #[error("{op} {path}: {source}", path = path.display())]
    Io {
        /// What was attempted.
        op: &'static str,
        /// On which path.
        path: PathBuf,
        /// The system error.
        source: std::io::Error,
    },
    /// The session ended under the daemon: the holder went away or the
    /// mount is gone.
    #[error("the FUSE session is gone: {0}")]
    SessionGone(String),
    /// The platform cannot run snapfs.
    #[error("snapfs runs on Linux only")]
    Platform,
}

impl Classify for DaemonError {
    fn kind(&self) -> ErrorKind {
        match self {
            DaemonError::NoHolder { .. } | DaemonError::SessionGone(_) => ErrorKind::Unavailable,
            DaemonError::StoreFormat { .. } | DaemonError::Platform => ErrorKind::Unsupported,
            DaemonError::StoreVersion { .. } => ErrorKind::Corrupt,
            DaemonError::Store(StoreError::Locked { .. }) => ErrorKind::Refused,
            DaemonError::Store(error) if error.is_corrupt() => ErrorKind::Corrupt,
            DaemonError::Store(_) | DaemonError::Io { .. } => ErrorKind::Internal,
            DaemonError::Durable(error) => error.kind(),
            DaemonError::Snapfs(error) => error.kind(),
            DaemonError::Fuse(error) => error.kind(),
            DaemonError::Upstream(error) => error.kind(),
        }
    }

    fn code(&self) -> &'static str {
        match self {
            DaemonError::NoHolder { .. } => "snapfs.daemon.no_holder",
            DaemonError::StoreFormat { .. } => "snapfs.daemon.store_format",
            DaemonError::StoreVersion { .. } => "snapfs.daemon.store_version",
            DaemonError::Store(StoreError::Locked { .. }) => "snapfs.daemon.store_locked",
            DaemonError::Store(_) => "snapfs.daemon.store",
            DaemonError::Durable(_) => "snapfs.daemon.durable",
            DaemonError::Snapfs(error) => error.code(),
            DaemonError::Fuse(error) => error.code(),
            DaemonError::Upstream(error) => error.code(),
            DaemonError::Io { .. } => "snapfs.daemon.io",
            DaemonError::SessionGone(_) => "snapfs.daemon.session_gone",
            DaemonError::Platform => "snapfs.daemon.platform",
        }
    }
}

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> DaemonError {
    let path = path.to_path_buf();
    move |source| DaemonError::Io { op, path, source }
}

/// Check `store/VERSION`, or write it at the first start.
///
/// The file holds the decimal store format version and a newline. A
/// store that states another version is refused. A store directory that
/// holds trees, blobs, roots or collisions and no `VERSION` is refused
/// too: what wrote it is unknown. Only a store that holds none of them
/// is new, and gets the file by rename, synced with its directory.
pub fn check_store_version(layout: &NodeLayout) -> Result<(), DaemonError> {
    let path = layout.store_version();
    let supported = hr_store::FORMAT_VERSION;
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let found = text
                .strip_suffix('\n')
                .and_then(|digits| digits.parse::<u32>().ok())
                // One version has one spelling.
                .filter(|found| format!("{found}\n") == text)
                .ok_or_else(|| DaemonError::StoreVersion {
                    path: path.clone(),
                    detail: "it is not a decimal number and a newline".to_owned(),
                })?;
            if found == supported {
                Ok(())
            } else {
                Err(DaemonError::StoreFormat { found, supported })
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            for part in [layout.trees(), layout.blobs(), layout.roots(), layout.collisions()] {
                if part.try_exists().map_err(io_error("look for", &part))? {
                    return Err(DaemonError::StoreVersion {
                        path,
                        detail: format!("it is absent, and {} exists", part.display()),
                    });
                }
            }
            let store = layout.store();
            std::fs::create_dir_all(&store).map_err(io_error("create", &store))?;
            write_atomic(&path, format!("{supported}\n").as_bytes(), Durability::FileAndDirectory)?;
            Ok(())
        }
        Err(error) => Err(io_error("read", &path)(error)),
    }
}

/// Open the node store for writing, after [`check_store_version`]. The
/// store's lock refuses a second writer.
pub fn open_stores(layout: &NodeLayout) -> Result<FetchStores, DaemonError> {
    check_store_version(layout)?;
    Ok(FetchStores {
        trees: Arc::new(TreeStore::open(&layout.trees())?),
        blobs: Arc::new(BlobStore::open(&layout.blobs())?),
        roots: Arc::new(Roots::open(&layout.roots())?),
    })
}

/// Apply the FORGET and BATCH_FORGET messages the holder kept while no
/// snapfs was attached: step 5 of a start, before any request thread
/// runs. Returns how many were applied. A message that is not a forget
/// is not answered: its request was not read by this process.
pub fn apply_forgets(
    fs: &Arc<Snapfs>,
    forgets: &[Vec<u8>],
    transport: &Arc<dyn Transport>,
) -> usize {
    let mut buffers = ThreadBuffers::new();
    forgets
        .iter()
        .filter(|message| {
            abi::InHeader::parse(message).is_some_and(|header| {
                matches!(header.opcode, abi::Opcode::Forget | abi::Opcode::BatchForget)
            }) && fs.handle(message, &mut buffers, transport) == Handled::NoReply
        })
        .count()
}

/// Steps 2 and 3 of a drain: take the ages of the parked READs, shut the
/// fetcher down, which abandons each of them, and tell the holder.
/// Nothing is written to the kernel. Returns the number of ages sent.
///
/// An `Err` means the holder was not told. The READs are abandoned all
/// the same, and the holder then bounds them from their resend, as after
/// a crash.
pub fn drain(
    fs: &Snapfs,
    fetcher: &Fetcher,
    holder: &dyn HolderLink,
    now: Instant,
) -> Result<usize, FuseError> {
    let ages = fs.parked_ages(now);
    fetcher.shutdown();
    holder.release(&ages)?;
    Ok(ages.len())
}

/// The event log of the process, with its losses counted: an event that
/// finds the writer's queue full is dropped by the sink, and shows as
/// `events.dropped` in the process's counters.
#[derive(Debug)]
pub struct CountedSink {
    log: JsonLinesSink,
    counters: Arc<Counters>,
    counted: AtomicU64,
}

impl CountedSink {
    /// Open or create the event log at `path`.
    pub fn open(path: &Path, counters: Arc<Counters>) -> std::io::Result<CountedSink> {
        Ok(CountedSink { log: JsonLinesSink::open(path)?, counters, counted: AtomicU64::new(0) })
    }

    /// Write out every queued event and stop the writer.
    pub fn close(&self) {
        self.log.close();
        self.count();
    }

    fn count(&self) {
        let dropped = self.log.dropped();
        let before = self.counted.fetch_max(dropped, Ordering::Relaxed);
        if dropped > before {
            self.counters.add(Counter::EventsDropped, dropped - before);
        }
    }
}

impl EventSink for CountedSink {
    fn emit(&self, event: &Event) {
        self.log.emit(event);
        self.count();
    }
}

/// Run the daemon over the server the configuration names, until it is
/// drained (`Ok`) or the session ends under it. Call it on the main
/// thread, before the process has another: the termination signals are
/// blocked here for every thread that starts later.
pub fn run(config: &Config) -> Result<(), DaemonError> {
    session::run(config)
}

/// [`run`] over any upstream: the seam for tests that have no server.
/// The threads the caller started before, the upstream's among them,
/// do not have the termination signals blocked: such a process is ended
/// by a `Drain` request, not by a signal.
pub fn run_with(config: &Config, upstream: Arc<dyn Upstream>) -> Result<(), DaemonError> {
    session::run_with(config, upstream)
}

#[cfg(not(target_os = "linux"))]
mod session {
    use super::*;

    pub(super) fn run(_config: &Config) -> Result<(), DaemonError> {
        Err(DaemonError::Platform)
    }

    pub(super) fn run_with(
        _config: &Config,
        _upstream: Arc<dyn Upstream>,
    ) -> Result<(), DaemonError> {
        Err(DaemonError::Platform)
    }
}

#[cfg(target_os = "linux")]
mod session {
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Mutex, PoisonError};
    use std::time::{SystemTime, UNIX_EPOCH};

    use hr_api::event::op;
    use hr_fuse::holder::{self, MAX_AGES, PacketKind, RequestAge};
    use hr_fuse::linux;

    use super::*;
    use crate::adapters::{FetchMisses, RootsCatalog};
    use crate::control::{ControlServer, ControlState, PROCESS};
    use crate::core::{SnapfsDeps, serve};
    use crate::node::{self, NodeTable};

    /// A wake of the main thread: a request thread ended.
    const WAKE_THREAD: u8 = b'T';

    /// A wake of the main thread: the reply to a `Drain` was written.
    const WAKE_DRAIN: u8 = b'D';

    /// The connection to the holder. The main thread is its one reader;
    /// a `Counters` reply reaches whoever asked through a channel.
    struct HolderConnection {
        connection: OwnedFd,
        /// One exchange at a time. Held across the send and the wait for
        /// the reply, which [`HOLDER_ANSWER_BOUND`] bounds.
        replies: Mutex<Receiver<Vec<(String, u64)>>>,
    }

    impl HolderConnection {
        fn send(&self, kind: PacketKind, body: &[u8]) -> Result<(), FuseError> {
            linux::send_packet(&self.connection, &holder::packet(kind, body), &[])
        }
    }

    impl HolderLink for HolderConnection {
        fn counters(&self) -> Option<Vec<(String, u64)>> {
            let replies = self.replies.lock().unwrap_or_else(PoisonError::into_inner);
            // A reply that came after its asker gave up is not this
            // asker's.
            while replies.try_recv().is_ok() {}
            self.send(PacketKind::Counters, &[]).ok()?;
            replies.recv_timeout(HOLDER_ANSWER_BOUND).ok()
        }

        fn release(&self, ages: &[RequestAge]) -> Result<(), FuseError> {
            for some in ages.chunks(MAX_AGES) {
                self.send(PacketKind::Ages, &holder::encode_ages(some))?;
            }
            self.send(PacketKind::Release, &[])
        }
    }

    fn unix_ns() -> u64 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        u64::try_from(now.as_nanos()).unwrap_or(u64::MAX)
    }

    fn nanos(duration: Duration) -> u64 {
        u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
    }

    /// Listen on the control socket: mode 0600. A socket file that is
    /// there is a dead snapfs's: this process holds the store's lock and
    /// the holder's one attachment, so no live snapfs listens on it.
    fn listen(path: &Path) -> Result<UnixListener, DaemonError> {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error("remove the stale", path)(error)),
        }
        let listener = UnixListener::bind(path).map_err(io_error("bind", path))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(io_error("restrict", path))?;
        Ok(listener)
    }

    /// Wake the main thread.
    fn wake(mut pipe: &UnixStream, what: u8) {
        // A full pipe already wakes the reader.
        let _ = pipe.write(&[what]);
    }

    /// Why the main thread stopped waiting.
    enum End {
        /// A drain, and what asked for it.
        Drain(&'static str),
        /// The session is gone, and how that showed.
        Gone(String),
    }

    /// The node's name: the configured one, else the host name.
    fn node_id(config: &Config) -> String {
        if !config.node.node_id.is_empty() {
            return config.node.node_id.clone();
        }
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|name| name.trim().to_owned())
            .unwrap_or_default()
    }

    pub(super) fn run(config: &Config) -> Result<(), DaemonError> {
        // Before any thread exists, the upstream's runtime included:
        // each inherits the blocked signals, so that only the
        // descriptor reports them.
        let signals = linux::termination_signals()?;
        let upstream = hr_fetch::GrpcUpstream::new(&config.server, &config.repo.name)?
            .with_node(&node_id(config));
        serve_session(config, &signals, Arc::new(upstream))
    }

    pub(super) fn run_with(
        config: &Config,
        upstream: Arc<dyn Upstream>,
    ) -> Result<(), DaemonError> {
        let signals = linux::termination_signals()?;
        serve_session(config, &signals, upstream)
    }

    fn serve_session(
        config: &Config,
        signals: &OwnedFd,
        upstream: Arc<dyn Upstream>,
    ) -> Result<(), DaemonError> {
        let began = Instant::now();
        let (layout, run) = (config.node_layout(), config.run_layout());
        let counters = Arc::new(Counters::new());
        let events_path = layout.events(PROCESS);
        let sink = Arc::new(
            CountedSink::open(&events_path, Arc::clone(&counters))
                .map_err(io_error("open", &events_path))?,
        );
        let events: Arc<dyn EventSink> = Arc::clone(&sink) as Arc<dyn EventSink>;

        let stores = open_stores(&layout)?;

        let holder_socket = run.holder_socket();
        let attached = linux::attach(&holder_socket).map_err(|error| match error {
            FuseError::Os { .. } => DaemonError::NoHolder {
                socket: holder_socket.display().to_string(),
                detail: error.to_string(),
            },
            other => DaemonError::Fuse(other),
        })?;
        let handover = attached.handover;
        let session = handover.session;

        let mem = linux::map_node_memfd(&attached.node_table, handover.node_table_reserve)?;
        let nodes = NodeTable::open(mem, session, node::DEFAULT_SNAPSHOT_CAPACITY)?;
        nodes.count_into(Arc::clone(&counters));
        nodes.attach_collisions(&layout.collisions())?;

        let fetcher = Arc::new(Fetcher::new(
            upstream,
            stores.clone(),
            config.fetch.clone(),
            Arc::clone(&counters),
            Arc::clone(&events),
        ));
        // The cap is the node's whole disk budget: the mirror and the
        // templates count against it too, and their owner is the agent.
        fetcher.set_store_limit(Some(config.store.max_bytes));
        let deps = SnapfsDeps {
            trees: Arc::clone(&stores.trees),
            blobs: Arc::clone(&stores.blobs),
            nodes,
            catalog: Arc::new(RootsCatalog::new(Arc::clone(&stores.roots))),
            misses: Arc::new(FetchMisses::new(Arc::clone(&fetcher))),
            counters: Arc::clone(&counters),
            events: Arc::clone(&events),
        };
        let mut settings = config.snapfs.clone();
        settings.park_timeout_ms = u64::from(handover.park_timeout_ms);
        settings.threads = u32::from(handover.threads);
        let fs = Snapfs::new(deps, handover.negotiated, settings)?;
        // Only the owners this process's user namespace maps: all of
        // them on real root, one in the rootless tier.
        fs.serve_owners(hr_common::IdMap::of_process().clone());

        let transports: Vec<Arc<dyn Transport>> = attached
            .descriptors
            .into_iter()
            .map(|descriptor| Arc::new(descriptor) as Arc<dyn Transport>)
            .collect();
        let Some(first) = transports.first() else {
            return Err(DaemonError::Fuse(FuseError::Malformed {
                what: "holder hello",
                detail: "no FUSE descriptor".to_owned(),
            }));
        };
        let forgets = apply_forgets(&fs, &attached.batch.forgets, first);
        fs.seed_ages(&attached.batch.ages, Instant::now());

        // Take the session: ask every unanswered request back, then say
        // so. From here the holder reads nothing.
        first.send(&[&abi::resend_notification()]).map_err(FuseError::Transport)?;
        let (replies_in, replies) = channel();
        let link = Arc::new(HolderConnection {
            connection: attached.connection,
            replies: Mutex::new(replies),
        });
        // The connection is never closed by this process. The holder
        // acts when it closes, and that must be when the process is
        // gone: a request thread that still ran would read what the
        // holder's resend returned to the queue, and take it with it.
        std::mem::forget(Arc::clone(&link));
        link.send(PacketKind::Serving, &[])?;

        let (wake_in, mut wake_out) =
            UnixStream::pair().map_err(io_error("make", Path::new("the wake pipe")))?;
        let wake_fd: OwnedFd = wake_out
            .try_clone()
            .and_then(|clone| wake_out.set_nonblocking(true).map(|()| clone))
            .map_err(io_error("set up", Path::new("the wake pipe")))?
            .into();

        let running = Arc::new(AtomicUsize::new(transports.len()));
        for (index, transport) in transports.iter().enumerate() {
            let (fs, transport) = (Arc::clone(&fs), Arc::clone(transport));
            let running = Arc::clone(&running);
            let wake_in =
                wake_in.try_clone().map_err(io_error("clone", Path::new("the wake pipe")))?;
            std::thread::Builder::new()
                .name(format!("snapfs-req-{index}"))
                .spawn(move || {
                    if let Err(error) = serve(&fs, &transport) {
                        eprintln!("snapfs: request thread {index} ended: {error}");
                    }
                    running.fetch_sub(1, Ordering::AcqRel);
                    wake(&wake_in, WAKE_THREAD);
                })
                .map_err(io_error("start", Path::new("a request thread")))?;
        }

        let state = Arc::new(ControlState::new(
            Arc::clone(&fs),
            Arc::clone(&fetcher),
            session,
            Arc::clone(&link) as Arc<dyn HolderLink>,
        ));
        let control_socket = run.snapfs_socket();
        let control = ControlServer::start(
            listen(&control_socket)?,
            Arc::clone(&state),
            Box::new(move || wake(&wake_in, WAKE_DRAIN)),
        )
        .map_err(io_error("serve", &control_socket))?;

        let mut started = Event::ok(PROCESS, op::SNAPFS_START, unix_ns(), nanos(began.elapsed()));
        started.fields.insert("session".into(), format!("{session:016x}").into());
        started.fields.insert("parked".into(), attached.batch.ages.len().into());
        started.fields.insert("forgets".into(), forgets.into());
        started.fields.insert("threads".into(), transports.len().into());
        started.fields.insert("nodes".into(), fs.deps().nodes.len().into());
        events.emit(&started);
        eprintln!(
            "snapfs: session {session:016x} serves on {} threads, control at {}",
            transports.len(),
            control_socket.display()
        );

        let end = wait(signals, &link, &wake_fd, &mut wake_out, &running, &replies_in)?;
        match end {
            End::Drain(source) => {
                state.begin_drain();
                let told = drain(&fs, &fetcher, link.as_ref(), Instant::now());
                let busy = control.finish(CONTROL_DRAIN_BOUND);
                let _ = std::fs::remove_file(&control_socket);
                if source != "request" {
                    // A `Drain` request has its event from the control
                    // socket.
                    let mut event = Event::ok(PROCESS, op::CONTROL_REQUEST, unix_ns(), 0);
                    event.fields.insert("request".into(), "drain".into());
                    event.fields.insert("source".into(), source.into());
                    events.emit(&event);
                }
                match told {
                    Ok(ages) => eprintln!(
                        "snapfs: drained on a {source}: {ages} parked reads left to the holder, \
                         {busy} control calls cut"
                    ),
                    Err(error) => eprintln!(
                        "snapfs: drained on a {source}, and the holder was not told: {error}"
                    ),
                }
                sink.close();
                Ok(())
            }
            End::Gone(how) => {
                let _ = std::fs::remove_file(&control_socket);
                sink.close();
                Err(DaemonError::SessionGone(how))
            }
        }
    }

    /// Wait for what ends the daemon, and pass the holder's counters to
    /// whoever asked for them meanwhile.
    fn wait(
        signals: &OwnedFd,
        link: &HolderConnection,
        wake_fd: &OwnedFd,
        wake_out: &mut UnixStream,
        running: &AtomicUsize,
        replies: &Sender<Vec<(String, u64)>>,
    ) -> Result<End, DaemonError> {
        let mut packet = Vec::new();
        loop {
            let ready = linux::poll_readable(&[signals, &link.connection, wake_fd], None)?;
            if ready.first().copied().unwrap_or(false) {
                return Ok(End::Drain("signal"));
            }
            if ready.get(2).copied().unwrap_or(false) {
                let mut wakes = [0u8; 64];
                // Not blocking: a wake that another pass read is gone.
                let count = wake_out.read(&mut wakes).unwrap_or(0);
                if wakes[..count].contains(&WAKE_DRAIN) {
                    return Ok(End::Drain("request"));
                }
                if running.load(Ordering::Acquire) == 0 {
                    return Ok(End::Gone("every request thread has ended".to_owned()));
                }
            }
            if ready.get(1).copied().unwrap_or(false) {
                // Descriptors a packet of a later holder may carry are
                // closed here.
                drop(linux::recv_packet(&link.connection, &mut packet)?);
                if packet.is_empty() {
                    return Ok(End::Gone("the holder closed the connection".to_owned()));
                }
                // A kind this build does not know is ignored.
                if let (Some(PacketKind::Counters), body) = holder::split_packet(&packet)? {
                    // Nobody waits any more: the reply is dropped by the
                    // next asker.
                    let _ = replies.send(holder::decode_counters(body)?);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use hr_fuse::holder::HolderArgs;

    use super::*;

    #[test]
    fn the_holder_parses_the_arguments_the_configuration_renders() {
        // `hr-holder $(hr holder-args)`: the holder has no defaults, so
        // every number it runs with is the configuration's.
        let mut config = hr_api::Config::rig();
        config.snapfs.threads = 6;
        config.snapfs.park_timeout_ms = 2_500;
        let args = HolderArgs::parse(config.holder_args()).unwrap();
        assert_eq!(args.run_dir, config.node.run_dir);
        assert_eq!(u32::from(args.threads), config.snapfs.threads);
        assert_eq!(args.max_background, config.snapfs.max_background);
        assert_eq!(args.congestion_threshold, config.snapfs.congestion_threshold);
        assert_eq!(args.park_timeout.as_millis(), 2_500);
        assert_eq!(args.node_table_reserve, config.snapfs.node_table_reserve_bytes);
    }

    /// A directory of one test, removed when the test ends, also when
    /// it fails.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir()
                .join(format!("hr-snapfs-daemon-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_new_store_gets_its_version_and_any_other_is_refused() {
        let scratch = Scratch::new("version");
        let layout = NodeLayout::new(&scratch.0);
        // The first start writes the file, and opens the stores.
        let stores = open_stores(&layout).unwrap();
        let text = std::fs::read_to_string(layout.store_version()).unwrap();
        assert_eq!(text, format!("{}\n", hr_store::FORMAT_VERSION));
        // A second writer is refused by the store's lock.
        let second = open_stores(&layout).unwrap_err();
        assert_eq!(
            (second.kind(), second.code()),
            (ErrorKind::Refused, "snapfs.daemon.store_locked")
        );
        drop(stores);
        open_stores(&layout).unwrap();

        // Another version is refused, not migrated.
        std::fs::write(layout.store_version(), "999\n").unwrap();
        let other = open_stores(&layout).unwrap_err();
        assert!(matches!(other, DaemonError::StoreFormat { found: 999, .. }), "{other}");
        assert_eq!(other.kind(), ErrorKind::Unsupported);

        // A file that is not a version is refused, each way it can be
        // wrong.
        for damaged in ["", "1", "01\n", "one\n", "1\n\n", " 1\n"] {
            std::fs::write(layout.store_version(), damaged).unwrap();
            let error = check_store_version(&layout).unwrap_err();
            assert_eq!(error.code(), "snapfs.daemon.store_version", "{damaged:?}");
        }

        // A store with data and no version file is not guessed at.
        std::fs::remove_file(layout.store_version()).unwrap();
        let unversioned = open_stores(&layout).unwrap_err();
        assert_eq!(
            (unversioned.kind(), unversioned.code()),
            (ErrorKind::Corrupt, "snapfs.daemon.store_version")
        );
        assert!(!layout.store_version().exists());
    }

    #[test]
    fn dropped_events_show_in_the_counters() {
        let scratch = Scratch::new("events");
        let dir = &scratch.0;
        let counters = Arc::new(Counters::new());
        let sink =
            CountedSink::open(&dir.join("events/snapfs.jsonl"), Arc::clone(&counters)).unwrap();
        sink.emit(&Event::ok("snapfs", "snapfs.start", 1, 2));
        sink.close();
        assert_eq!(counters.get(Counter::EventsDropped), 0);
        let text = std::fs::read_to_string(dir.join("events/snapfs.jsonl")).unwrap();
        assert_eq!(hr_api::event::read_events(&text).unwrap().len(), 1);
        // After the close the writer is gone: the event is dropped, and
        // counted once.
        sink.emit(&Event::ok("snapfs", "control.request", 3, 4));
        sink.emit(&Event::ok("snapfs", "control.request", 5, 6));
        assert_eq!(counters.get(Counter::EventsDropped), 2);
    }
}
