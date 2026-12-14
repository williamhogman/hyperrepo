//! Support for the harness's own tests: a small seeded repository, the
//! stand-in tools, and a scripted agent.
//!
//! The scripted agent serves the agent socket with
//! `hr_api::control::serve_connection`, as the design asks. Behind the
//! socket it is stock git: a create is `git worktree add`, a remove is
//! `git worktree remove`. Its counters are scripted, so a test knows
//! what every reading must be.

// Helpers of an integration test are test code, and each test file uses
// its own part of them.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

use std::collections::BTreeMap;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hr_api::control::{
    AttachReply, CreateReply, HelloReply, PrefetchReply, ProcessCounters, RemoveReply, Reply,
    Request, StatsReply, WorktreeInfo, WorktreeRef, serve_connection,
};
use hr_bench::measure::{self, Tools};
use hr_bench::result::Machine;
use hr_bench::workload::{Params, RigConfig};
use hr_common::{ErrorInfo, ErrorKind, Slot, Tier, View, WorktreeId, WorktreeState};
use hr_testkit::{FixtureConfig, TempDir, generate_fixture};

/// A seeded repository and a scratch directory for one test.
pub(crate) struct Fixture {
    pub(crate) tmp: TempDir,
    /// The gitdir of the repository: the harness's source.
    pub(crate) source: PathBuf,
    /// The tip of `main`.
    pub(crate) head: String,
    /// Paths in the index at `main`.
    pub(crate) tracked: u64,
}

impl Fixture {
    pub(crate) fn new(name: &str) -> Fixture {
        let tmp = TempDir::new(&format!("hrb-{name}")).unwrap();
        let repo = tmp.path().join("repo");
        let info =
            generate_fixture(&repo, &FixtureConfig { seed: 8, files: 60, commits: 6 }).unwrap();
        Fixture {
            source: repo.join(".git"),
            head: info.head,
            tracked: info.tracked_paths as u64,
            tmp,
        }
    }

    /// The directory of the plain control arm and the harness's scratch.
    pub(crate) fn control_dir(&self) -> PathBuf {
        self.tmp.path().join("control")
    }

    /// A rig description with small sizes, the stand-in tools and a
    /// quiet machine: deterministic on any host.
    pub(crate) fn config(&self) -> RigConfig {
        let tools = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/tools");
        RigConfig {
            source: self.source.clone(),
            commit: self.head.clone(),
            control_dir: self.control_dir(),
            btrfs_dir: None,
            agent_socket: None,
            agent_pid: None,
            subject_specs: Vec::new(),
            build_commit: "test-build".into(),
            command: "hr-bench run (test)".into(),
            tools: Tools {
                rg: tools.join("rg"),
                strace: tools.join("strace"),
                meminfo: Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/meminfo"),
                ..Tools::default()
            },
            params: small_params(),
            indicative: false,
            quiet_wait: Duration::ZERO,
            machine: Some(quiet_machine()),
        }
    }
}

pub(crate) fn quiet_machine() -> Machine {
    Machine { host: "test".into(), kernel: "test".into(), cpus: 4, load1: 0.1 }
}

pub(crate) fn small_params() -> Params {
    Params {
        samples: 4,
        costly_samples: 2,
        status_samples: 2,
        crawl_samples: 2,
        fixed_point_passes: 4,
        concurrency: vec![1, 3],
        crawl_threads: vec![1, 2],
        parallel_worktrees: 2,
        distances: vec![1, 3],
        aged_distance: 3,
        dirty_mib: 2,
        density_live: 3,
        density_burst: 2,
        edits: 3,
        session_rounds: 5,
        ..Params::default()
    }
}

fn git(dir: &Path, args: &[&str]) -> bool {
    let mut command = Command::new("git");
    command.current_dir(dir).args(args);
    measure::run(measure::hermetic(&mut command)).unwrap().output.status.success()
}

fn refused(code: &str, message: &str) -> ErrorInfo {
    ErrorInfo { kind: ErrorKind::Refused, code: code.into(), message: message.into() }
}

/// What the scripted agent counts. Each field is a counter it reports.
#[derive(Default)]
struct Script {
    creates: u64,
    removes: u64,
    prefetches: u64,
    stats: u64,
    /// Report a daemon whose request count grows by a different amount
    /// between any two readings: a crawl that never settles.
    restless: bool,
    worktrees: BTreeMap<WorktreeId, PathBuf>,
}

/// A scripted agent on a socket.
pub(crate) struct FakeAgent {
    pub(crate) socket: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    script: Arc<Mutex<Script>>,
}

impl FakeAgent {
    /// Start an agent below `dir` that makes worktrees of `source`.
    ///
    /// Its counters: `create.count`, `remove.count` and
    /// `create.net_requests` (always 0) follow the requests;
    /// `fetch.requests` grows by 3 with every prefetch;
    /// `snapfs.roundtrips` is 5 times the number of stats readings up to
    /// the third and then stays, so a crawl loop sees 5, then 0, then 0;
    /// `hook.queries` grows by 10 and `hook.answers.slash` by 1 with
    /// every reading. The holder is reported down.
    pub(crate) fn start(dir: &Path, source: &Path) -> FakeAgent {
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let repo = dir.join("agent.git");
        assert!(git(
            dir,
            &["clone", "-q", "--bare", "--shared", &source.to_string_lossy(), "agent.git"]
        ));
        let socket = run.join("agent.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let script = Arc::new(Mutex::new(Script::default()));
        let next_id = AtomicU64::new(1);
        let slots = dir.join("slots");
        std::fs::create_dir_all(&slots).unwrap();
        let view = View { contract: 1, uid: 0, gid: 0 };

        let thread = {
            let (stop, script) = (stop.clone(), script.clone());
            std::thread::spawn(move || {
                let mut handler = |request: Request| -> Result<Reply, ErrorInfo> {
                    let mut script = script.lock().unwrap();
                    match request {
                        Request::Hello => Ok(Reply::Hello(HelloReply {
                            api_version: hr_api::control::CONTROL_API_VERSION,
                            agent_version: "fake".into(),
                            tier: Some(Tier::Privileged),
                            session: Some(1),
                            snapfs_up: true,
                            server_up: true,
                        })),
                        Request::Create(create) => {
                            let number = next_id.fetch_add(1, Ordering::Relaxed);
                            let mut bytes = [0_u8; 16];
                            bytes[8..].copy_from_slice(&number.to_be_bytes());
                            let id = WorktreeId::from_bytes(bytes);
                            let path = slots.join(format!("s{number:03}"));
                            let made = git(
                                &repo,
                                &[
                                    "worktree",
                                    "add",
                                    "-q",
                                    "--detach",
                                    &path.to_string_lossy(),
                                    &create.base,
                                ],
                            );
                            if !made {
                                return Err(refused("fake.create", "git worktree add failed"));
                            }
                            // The snapshot directory of the commit, as
                            // the run layout names it: here one more
                            // stock worktree.
                            let snapshot =
                                run.join("snap").join(view.to_string()).join(&create.base);
                            if !snapshot.exists() {
                                std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
                                let made = git(
                                    &repo,
                                    &[
                                        "worktree",
                                        "add",
                                        "-q",
                                        "--detach",
                                        &snapshot.to_string_lossy(),
                                        &create.base,
                                    ],
                                );
                                assert!(made, "snapshot worktree");
                            }
                            script.creates += 1;
                            script.worktrees.insert(id, path.clone());
                            Ok(Reply::Created(CreateReply {
                                worktree: WorktreeInfo {
                                    id,
                                    name: create.name.unwrap_or_default(),
                                    state: WorktreeState::Live,
                                    slot: Slot::new(u16::try_from(number % 900).unwrap()),
                                    path: Some(path),
                                    base: create.base.parse().unwrap(),
                                    view,
                                    tier: Tier::Privileged,
                                    created_unix_ms: 1,
                                },
                                template_hit: true,
                                net_requests: 0,
                                steps: Vec::new(),
                            }))
                        }
                        Request::Remove(remove) => {
                            let WorktreeRef::Id(id) = remove.worktree else {
                                return Err(refused("fake.remove", "the harness removes by id"));
                            };
                            let Some(path) = script.worktrees.remove(&id) else {
                                return Err(refused("fake.remove", "no such worktree"));
                            };
                            assert!(remove.force, "the harness always forces");
                            if !git(
                                &repo,
                                &["worktree", "remove", "--force", &path.to_string_lossy()],
                            ) {
                                return Err(refused("fake.remove", "git worktree remove failed"));
                            }
                            script.removes += 1;
                            Ok(Reply::Removed(RemoveReply {
                                id,
                                condemned: false,
                                steps: Vec::new(),
                            }))
                        }
                        Request::Stats => {
                            script.stats += 1;
                            let agent = [
                                ("create.count", script.creates),
                                ("create.net_requests", 0),
                                ("create.stamp_waits", 0),
                                ("create.template.misses", 0),
                                ("create.failed", 0),
                                ("remove.count", script.removes),
                                ("remove.condemned", 0),
                                ("remove.parked", 0),
                                ("remove.refused", 0),
                                ("fetch.requests", 3 * script.prefetches),
                                ("fetch.blob.batches", script.prefetches),
                                ("fetch.blob.count", script.prefetches),
                                ("fetch.bulk_switches", 0),
                                ("fetch.tree.calls", script.prefetches),
                                ("fetch.segment.calls", script.prefetches),
                                ("hook.queries", 10 * script.stats),
                                ("hook.answers.slash", script.stats),
                                ("hook.answers.empty", 9 * script.stats),
                                ("hook.answers.paths", 0),
                                ("hook.errors", 0),
                            ];
                            let counters = |pairs: &[(&str, u64)]| {
                                pairs
                                    .iter()
                                    .map(|(name, value)| ((*name).to_owned(), *value))
                                    .collect()
                            };
                            Ok(Reply::Stats(StatsReply {
                                processes: vec![
                                    ProcessCounters {
                                        process: "hyperrepod".into(),
                                        up: true,
                                        counters: counters(&agent),
                                    },
                                    ProcessCounters {
                                        process: "snapfs".into(),
                                        up: true,
                                        counters: counters(&[(
                                            "snapfs.roundtrips",
                                            if script.restless {
                                                // Triangular numbers: the
                                                // growth between readings
                                                // is never the same twice.
                                                script.stats * (script.stats + 1) / 2
                                            } else {
                                                5 * script.stats.min(3)
                                            },
                                        )]),
                                    },
                                    ProcessCounters {
                                        process: "hr-holder".into(),
                                        up: false,
                                        counters: BTreeMap::new(),
                                    },
                                ],
                                gauges: [("store.blobs".to_owned(), 0)].into(),
                            }))
                        }
                        Request::Detach => Ok(Reply::Detached { unmounted: 0, busy: Vec::new() }),
                        Request::Attach(_) => Ok(Reply::Attached(AttachReply {
                            attached: Vec::new(),
                            refused: Vec::new(),
                        })),
                        Request::Prefetch(prefetch) => {
                            script.prefetches += 1;
                            Ok(Reply::Prefetched(PrefetchReply {
                                commit: prefetch.base.parse().unwrap(),
                                net_requests: 3,
                                trees: 1,
                                blobs: u64::from(prefetch.blobs),
                                prewarmed: prefetch.prewarm,
                                template: prefetch.template,
                            }))
                        }
                        other => Err(refused("fake.request", &format!("unscripted {other:?}"))),
                    }
                };
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            serve_connection(&mut stream, &mut handler).unwrap();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("accept: {error}"),
                    }
                }
            })
        };
        FakeAgent { socket, stop, thread: Some(thread), script }
    }

    /// From now on, report a snapfs whose request count never settles.
    pub(crate) fn make_restless(&self) {
        self.script.lock().unwrap().restless = true;
    }

    /// Worktrees the agent still holds.
    pub(crate) fn live(&self) -> usize {
        self.script.lock().unwrap().worktrees.len()
    }

    /// Creations and removals served so far.
    pub(crate) fn served(&self) -> (u64, u64) {
        let script = self.script.lock().unwrap();
        (script.creates, script.removes)
    }
}

impl Drop for FakeAgent {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            // A test that already failed must not fail again here.
            let _ = thread.join();
        }
    }
}

/// Files and directories below `dir`, the gitdirs left out: what a test
/// compares to see that a run left nothing behind.
pub(crate) fn leftovers(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}
