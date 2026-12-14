//! One server, assembled from a state directory.
//!
//! ```text
//! <state>/mirror.git   the bare mirror (crate::mirror)
//!         store/       the server store: trees/ and blobs/ (hr-ingest)
//!         commits      the commit table (crate::ingest)
//!         refs.log     the ref log (crate::refs)
//!         leases       the lease table (crate::lease)
//!         events/      hyperrepo-server.jsonl
//! ```
//!
//! [`Server::open`] opens every part and starts no thread. A binary or
//! a test then runs two things: [`Server::run_upkeep`] on a plain thread
//! (fetch, ingest, publish, sweep the leases) and [`Server::serve`] on a
//! tokio runtime built by [`runtime`] (the gRPC service). The ingest
//! worker starts its own thread at the first commit. [`Server::stop`]
//! ends upkeep and the git processes the server waits for.
//!
//! Every bound the server keeps is in [`Limits`], with the defaults the
//! modules state. They are agent defaults (Proposed); no configuration
//! key sets them yet.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use hr_api::Config;
use hr_api::event::{Event, EventSink, op};
use hr_common::Counters;
use hr_ingest::IngestStore;
use hr_proto::v1::hyperrepo_server::HyperrepoServer;
use tokio::net::TcpListener;
use tonic::transport::server::TcpIncoming;

use crate::ingest::{CheckLimits, IngestDeps, IngestWorker, lfs_policy};
use crate::lease::Leases;
use crate::mirror::{FETCH_LIMIT, GIT_LIMIT, Mirror};
use crate::refs::{RefHub, check_patterns};
use crate::service::{STREAM_PRODUCERS, STREAM_STALL, Service, ServiceDeps, UNARY_PLACES};
use crate::upkeep::{Upkeep, UpkeepDeps};
use crate::{PROCESS, ServerError, nanos, unix_now};

/// How long a `WatchRefs` stream stays silent before a heartbeat.
pub const HEARTBEAT: Duration = Duration::from_secs(15);

/// How long a stopping server waits for the calls in flight. A node
/// that stopped reading must not keep the server from stopping.
pub const STOP_GRACE: Duration = Duration::from_secs(5);

/// Upkeep passes between two lease sweeps: expiry is counted in days,
/// so a sweep every pass would be a git process for nothing.
const SWEEP_EVERY: u32 = 60;

/// The bounds one server keeps. Each default is the constant its module
/// states and explains; a test runs a server with smaller ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// How long one fetch from upstream may take (`mirror::FETCH_LIMIT`).
    pub fetch: Duration,
    /// How long any other git process on the mirror may take
    /// (`mirror::GIT_LIMIT`).
    pub git: Duration,
    /// The bounds of one attribute check (`ingest::CheckLimits`).
    pub check: CheckLimits,
    /// How long a stream's producer waits for a node that takes no
    /// message (`service::STREAM_STALL`).
    pub stream_stall: Duration,
    /// Stream producers that run at one time
    /// (`service::STREAM_PRODUCERS`).
    pub stream_producers: usize,
    /// Blocking parts of `ResolveRef` and `Lease` calls that run at one
    /// time (`service::UNARY_PLACES`).
    pub unary_places: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            fetch: FETCH_LIMIT,
            git: GIT_LIMIT,
            check: CheckLimits::default(),
            stream_stall: STREAM_STALL,
            stream_producers: STREAM_PRODUCERS,
            unary_places: UNARY_PLACES,
        }
    }
}

/// The builder of the runtime a server with these limits is served on:
/// a blocking thread for every place of the service, so that a call
/// that holds a place never waits for a thread
/// (`service::BLOCKING_THREADS` with the defaults). The binary builds
/// it as it is; a test may set the worker threads.
#[must_use]
pub fn runtime(limits: &Limits) -> tokio::runtime::Builder {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .enable_all()
        .max_blocking_threads(limits.stream_producers.saturating_add(limits.unary_places).max(1))
        .thread_name("hr-server");
    builder
}

/// What a server is opened with: the `repo` and `service` sections of
/// the configuration, as far as the server reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerOptions {
    /// The repository's name (`repo.name`).
    pub repository: String,
    /// Server state (`service.state_dir`).
    pub state_dir: PathBuf,
    /// The upstream git URL (`service.upstream`).
    pub upstream: String,
    /// Ref patterns that are ingested as they move
    /// (`service.watched_refs`).
    pub watched_refs: Vec<String>,
    /// Whether ingest resolves LFS pointers (`service.resolve_lfs`).
    pub resolve_lfs: bool,
    /// The stock git binary (`repo.git`).
    pub git: PathBuf,
    /// How long a `WatchRefs` stream stays silent before a heartbeat.
    pub heartbeat: Duration,
    /// The bounds the server keeps.
    pub limits: Limits,
}

impl ServerOptions {
    /// The options a configuration states.
    #[must_use]
    pub fn from_config(config: &Config) -> ServerOptions {
        ServerOptions {
            repository: config.repo.name.clone(),
            state_dir: config.service.state_dir.clone(),
            upstream: config.service.upstream.clone(),
            watched_refs: config.service.watched_refs.clone(),
            resolve_lfs: config.service.resolve_lfs,
            git: config.repo.git.clone(),
            heartbeat: HEARTBEAT,
            limits: Limits::default(),
        }
    }

    /// The bare mirror.
    #[must_use]
    pub fn mirror_path(&self) -> PathBuf {
        self.state_dir.join("mirror.git")
    }

    /// The server store.
    #[must_use]
    pub fn store_path(&self) -> PathBuf {
        self.state_dir.join("store")
    }

    /// The event log.
    #[must_use]
    pub fn events_path(&self) -> PathBuf {
        self.state_dir.join("events").join(format!("{PROCESS}.jsonl"))
    }
}

/// One server.
pub struct Server {
    options: ServerOptions,
    ingest: Arc<IngestWorker>,
    refs: Arc<RefHub>,
    leases: Arc<Leases>,
    upkeep: Arc<Upkeep>,
    mirror: Mirror,
    counters: Arc<Counters>,
    events: Arc<dyn EventSink>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").field("options", &self.options).finish_non_exhaustive()
    }
}

impl Server {
    /// Open every part under `options.state_dir`, creating what is
    /// absent. Starts no thread and does not fetch. Fails before it
    /// touches the disk when a watched ref is not a ref pattern.
    pub fn open(options: ServerOptions, events: Arc<dyn EventSink>) -> Result<Server, ServerError> {
        check_patterns("service.watched_refs", &options.watched_refs)?;
        let state = &options.state_dir;
        std::fs::create_dir_all(state).map_err(|source| hr_common::durable::DurableError::Io {
            op: "create",
            path: state.clone(),
            source,
        })?;
        let counters = Arc::new(Counters::new());
        let mirror = Mirror::new(&options.mirror_path(), &options.upstream)
            .with_git(&options.git)
            .with_limits(options.limits.fetch, options.limits.git);
        let policy = lfs_policy(options.resolve_lfs, mirror.path());
        let store = Arc::new(IngestStore::open(&options.store_path(), policy)?);
        if store.needs_repair() {
            // Said once, where an operator looks: until the store's
            // owner declares it whole, every commit is ingested again
            // in full before it is called ingested.
            let mut event = Event::ok(PROCESS, op::PROCESS_START, nanos(unix_now()), 0);
            event.fields.insert("store_needs_repair".into(), true.into());
            event.fields.insert("damage".into(), format!("{:?}", store.damage()).into());
            events.emit(&event);
        }
        let ingest = Arc::new(IngestWorker::open(IngestDeps {
            store,
            mirror: mirror.clone(),
            commits: state.join("commits"),
            counters: Arc::clone(&counters),
            events: Arc::clone(&events),
            check: options.limits.check,
        })?);
        let refs = Arc::new(RefHub::open(&state.join("refs.log"))?);
        let leases = Arc::new(Leases::open(&state.join("leases"), &mirror)?);
        let upkeep = Arc::new(Upkeep::new(UpkeepDeps {
            mirror: mirror.clone(),
            ingest: Arc::clone(&ingest),
            refs: Arc::clone(&refs),
            watched: options.watched_refs.clone(),
            counters: Arc::clone(&counters),
            events: Arc::clone(&events),
        })?);
        Ok(Server { options, ingest, refs, leases, upkeep, mirror, counters, events })
    }

    /// The ingest worker.
    #[must_use]
    pub fn ingest(&self) -> &Arc<IngestWorker> {
        &self.ingest
    }

    /// The ref log.
    #[must_use]
    pub fn refs(&self) -> &Arc<RefHub> {
        &self.refs
    }

    /// The lease table.
    #[must_use]
    pub fn leases(&self) -> &Arc<Leases> {
        &self.leases
    }

    /// Upkeep.
    #[must_use]
    pub fn upkeep(&self) -> &Arc<Upkeep> {
        &self.upkeep
    }

    /// The server's counters.
    #[must_use]
    pub fn counters(&self) -> &Arc<Counters> {
        &self.counters
    }

    /// The gRPC service over this server's parts.
    #[must_use]
    pub fn service(&self) -> Service {
        Service::new(ServiceDeps {
            repository: self.options.repository.clone(),
            // On one host a node fetches history from the mirror's path.
            mirror_url: self.options.mirror_path().to_string_lossy().into_owned(),
            ingest: Arc::clone(&self.ingest),
            refs: Arc::clone(&self.refs),
            leases: Arc::clone(&self.leases),
            upkeep: Arc::clone(&self.upkeep),
            counters: Arc::clone(&self.counters),
            events: Arc::clone(&self.events),
            heartbeat: self.options.heartbeat,
            stall: self.options.limits.stream_stall,
            producers: self.options.limits.stream_producers,
            unary: self.options.limits.unary_places,
        })
    }

    /// The server is stopping: upkeep ends after the pass it is in, and
    /// every git process the server waits for (a fetch, an attribute
    /// check, a lease's ref update) is stopped, so that the pass and
    /// the ingest in progress end now and not when git does. A git that
    /// holds a ref lock is let go on until it holds none, and one that
    /// has not ended `mirror::GIT_STOP_GRACE` later is killed. No git
    /// process starts after this. The gRPC service is stopped by the
    /// future given to [`Server::serve`].
    pub fn stop(&self) {
        self.upkeep.stop();
        self.mirror.interrupt();
    }

    /// Run upkeep until [`Upkeep::stop`]: a pass at once, then one every
    /// `interval` and whenever poked, and a lease sweep at the first
    /// pass and every sixtieth after it. Blocking: for a plain
    /// thread.
    pub fn run_upkeep(&self, interval: Duration) {
        let passes = std::sync::atomic::AtomicU32::new(0);
        self.upkeep.run(interval, &|| {
            let pass = passes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if !pass.is_multiple_of(SWEEP_EVERY) {
                return;
            }
            if let Err(error) = self.leases.sweep(unix_now().as_secs()) {
                let event = Event::ok(PROCESS, op::MIRROR_UPKEEP, nanos(unix_now()), 0);
                self.events.emit(&event.failed(&error));
            }
        });
    }

    /// Serve the gRPC service on `listener` until `shutdown` resolves,
    /// then until the calls in flight end or [`STOP_GRACE`] passes.
    /// Watches are ended at that moment: a `WatchRefs` stream has no
    /// end of its own, and one open stream would keep the server from
    /// stopping. The HTTP/2 windows and the message bound are the
    /// protocol's (`hr_proto`).
    pub async fn serve(
        &self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), ServerError> {
        let service = HyperrepoServer::new(self.service())
            .max_decoding_message_size(hr_proto::MAX_MESSAGE_BYTES)
            .max_encoding_message_size(hr_proto::MAX_MESSAGE_BYTES);
        let incoming = TcpIncoming::from(listener).with_nodelay(Some(true));
        let refs = Arc::clone(&self.refs);
        let (stopping, mut stopped) = tokio::sync::watch::channel(false);
        let shutdown = async move {
            shutdown.await;
            refs.close();
            stopping.send_replace(true);
        };
        let serving = tonic::transport::Server::builder()
            .initial_stream_window_size(hr_proto::H2_STREAM_WINDOW)
            .initial_connection_window_size(hr_proto::H2_CONNECTION_WINDOW)
            .add_service(service)
            .serve_with_incoming_shutdown(incoming, shutdown);
        // The end of the grace period: a connection whose peer no longer
        // answers is dropped with the server.
        let grace = async move {
            if stopped.wait_for(|stopping| *stopping).await.is_ok() {
                tokio::time::sleep(STOP_GRACE).await;
            } else {
                // The server ended by itself; `serving` says how.
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(serving, grace);
        std::future::poll_fn(|context| {
            if let Poll::Ready(served) = serving.as_mut().poll(context) {
                return Poll::Ready(served.map_err(|error| ServerError::Task {
                    what: "the gRPC server",
                    detail: error.to_string(),
                }));
            }
            grace.as_mut().poll(context).map(|()| Ok(()))
        })
        .await
    }
}

/// The address `listen` names, bound. `listen` is `host:port`.
pub async fn bind(listen: &str) -> Result<TcpListener, ServerError> {
    TcpListener::bind(listen).await.map_err(|error| ServerError::Invalid {
        field: "service.listen",
        reason: format!("cannot listen on {listen}: {error}"),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier, Mutex};

    use super::*;

    /// The runtime of a server has a blocking thread for every place of
    /// its service, and no more.
    #[test]
    fn the_runtime_has_a_blocking_thread_for_every_place_and_no_more() {
        // As many blocking tasks as the defaults have places run at one
        // time: each waits until all of them do. With one thread fewer
        // the barrier never opens.
        let limits = Limits::default();
        let places = limits.stream_producers + limits.unary_places;
        assert_eq!(places, crate::service::BLOCKING_THREADS);
        let built = runtime(&limits).worker_threads(1).build().unwrap();
        let barrier = Arc::new(Barrier::new(places));
        let tasks: Vec<_> = (0..places)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                built.spawn_blocking(move || {
                    barrier.wait();
                })
            })
            .collect();
        let all_ran = built.block_on(async {
            let all = async {
                for task in tasks {
                    task.await.unwrap();
                }
            };
            tokio::time::timeout(Duration::from_secs(120), all).await.is_ok()
        });
        // Not waited for: a task that never ran is still at the barrier.
        built.shutdown_background();
        assert!(all_ran, "{places} blocking tasks did not all run at one time");

        // No more: a task beyond the places waits for a thread.
        let small = Limits { stream_producers: 2, unary_places: 1, ..Limits::default() };
        let built = runtime(&small).worker_threads(1).build().unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        let staying: Vec<_> = (0..3)
            .map(|_| {
                let held = Arc::clone(&held);
                built.spawn_blocking(move || {
                    let _ = held.lock().unwrap().recv();
                })
            })
            .collect();
        let fourth = built.spawn_blocking(|| 7);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!fourth.is_finished(), "a fourth blocking task ran beside three");
        for _ in 0..3 {
            release.send(()).unwrap();
        }
        built.block_on(async {
            assert_eq!(fourth.await.unwrap(), 7);
            for task in staying {
                task.await.unwrap();
            }
        });
    }
}
