//! The background half of the agent on real git and real overlays:
//! Linux, root.
//!
//! Run by `scripts/vm-background.sh root` in the test VM. The agent is
//! the library's `Agent` with the threads the binary starts (the ref
//! watch and its second stage, the mirror upkeep, the reap worker and
//! the background worker) over the kernel's mounts, stock git and the
//! system clock, serving its real socket; `hr` and `hr-fsmonitor` are the
//! built binaries, run as the worktrees' owner.
//!
//! Two things stand in for processes that are other packages' work, as
//! in `tests/vm.rs`: the server is `hr_fetch::FakeUpstream`, and snapfs
//! is `DirSnapfs` below, which answers the agent's calls by putting a
//! plain checkout of the commit at the path snapfs would serve it at and
//! its trees into the node's tree store. The mirror URL the fake server
//! reports is a real bare repository, so every fetch is stock git's.
//! What that leaves untested here is named in the crate's README: the
//! request counts of a pre-warm, and everything else that needs a FUSE
//! session.
//!
//! Data is under `/var/lib/hyperrepo/p9-background`, mount points under
//! `/tmp/hr-p9-background-*`. Every test prints `SKIPPED` and returns
//! where it cannot run.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(not(target_os = "linux"))]
#[test]
fn the_background_suite_needs_linux() {
    println!("{}", hr_testkit::privilege::skip_unless(false, "Linux and root").unwrap());
}

#[cfg(target_os = "linux")]
mod support;

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsString;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use hr_api::control::{
        AgentClient, CreateRequest, RemoveRequest, Reply, Request, WorktreeInfo, WorktreeRef,
    };
    use hr_api::event::{EventSink, MemorySink, Outcome, op};
    use hr_api::snapfs::{SnapfsReply, SnapfsRequest};
    use hr_api::{ClientError, Config, Event};
    use hr_common::error::ErrorKind;
    use hr_common::frame::FrameError;
    use hr_common::{
        Counter, Counters, ErrorInfo, SnapshotId, Token, View, VolumeLayout, WorktreeId,
        WorktreeState,
    };
    use hr_core::{Oid, Owner};
    use hr_fetch::FakeUpstream;
    use hr_fetch::fake::Call;
    use hr_store::{BlobStore, TreeStore};
    use hr_testkit::mounts::MountTable;
    use hr_testkit::privilege::{Privileges, skip_unless};
    use hr_worktree::lifecycle::{CreateSpec, Deps};
    use hr_worktree::mount::linux::KernelMounter;
    use hr_worktree::template::{self, Template, TemplateKey};
    use hr_worktree::{Lifecycle, gitdir};
    use hyperrepod::agent::{Agent, AgentDeps, Peer, TierState, lifecycle_events};
    use hyperrepod::clock::SystemClock;
    use hyperrepod::probe::SystemProbe;
    use hyperrepod::snapfs::SnapfsApi;
    use hyperrepod::{bake, mirror, prewarm, reaper, refs};

    use crate::support::{
        AsOwner, Git, Repo, commit_of, import_trees, machine_tier, plain_snapshot, small_repo,
        text, unmount_and_remove,
    };

    /// Where this suite keeps data in the VM.
    const DATA: &str = "/var/lib/hyperrepo/p9-background";

    /// The read-only fixtures of the VM.
    const MONO: &str = "/var/lib/hyperrepo/mono.git";
    const PLAIN: &str = "/var/lib/hyperrepo/plain";

    const MAIN: &str = "refs/heads/main";
    const ROOT: Peer = Peer { uid: 0, gid: 0, pid: 1 };

    /// The owner of a view as a caller: this process. The rootless tier
    /// asks whether the caller's process sees the node's mounts.
    fn owner_peer(view: View) -> Peer {
        Peer { uid: view.uid, gid: view.gid, pid: std::process::id() }
    }

    /// The INIT flags a session must report: zero-message opens and the
    /// resend notification.
    const SESSION_FLAGS: u64 = (1 << 17) | (1 << 24) | (1 << 39);

    fn knob(name: &str, default: usize) -> usize {
        std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
    }

    fn load_average() -> String {
        std::fs::read_to_string("/proc/loadavg")
            .map(|text| text.split(' ').take(3).collect::<Vec<_>>().join("/"))
            .unwrap_or_default()
    }

    #[allow(clippy::cast_precision_loss)]
    fn millis(ns: u64) -> f64 {
        ns as f64 / 1e6
    }

    /// Wait until `done` holds, at most `bound`.
    fn until(what: &str, bound: Duration, done: impl Fn() -> bool) {
        let deadline = Instant::now() + bound;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The snapfs of this suite: a plain checkout per snapshot.
    ///
    /// `EnsureSnapshot` imports the commit's trees into the node's tree
    /// store through a writer of its own, as snapfs does, checks the
    /// commit out with the contract's owner and clean times, links it at
    /// the path snapfs would serve it at and hands out a pin. Every
    /// request is logged, and the pins that are held are known.
    struct DirSnapfs {
        config: Config,
        /// A repository that holds every commit a test asks for.
        source: PathBuf,
        /// Stock git as a user that may read `source`.
        git: Git,
        /// Where the checkouts go.
        lowers: PathBuf,
        state: Mutex<DirState>,
    }

    #[derive(Default)]
    struct DirState {
        requests: Vec<SnapfsRequest>,
        next_pin: u64,
        held: BTreeSet<u64>,
        /// Commits whose trees are in the store, and their root trees.
        imported: BTreeMap<Oid, Oid>,
        /// Commits served from a directory that exists already.
        ready: BTreeMap<Oid, PathBuf>,
        down: bool,
    }

    impl DirSnapfs {
        fn new(config: &Config, source: &Path, git: Git, lowers: &Path) -> DirSnapfs {
            // snapfs makes the tree store; the agent opens it read-only.
            drop(TreeStore::open(&config.node_layout().trees()).unwrap());
            DirSnapfs {
                config: config.clone(),
                source: source.to_path_buf(),
                git,
                lowers: lowers.to_path_buf(),
                state: Mutex::new(DirState { next_pin: 1, ..DirState::default() }),
            }
        }

        /// Serve a commit from a checkout that exists.
        fn serve_existing(&self, commit: Oid, dir: &Path) {
            self.state.lock().unwrap().ready.insert(commit, dir.to_path_buf());
        }

        fn requests(&self) -> Vec<SnapfsRequest> {
            self.state.lock().unwrap().requests.clone()
        }

        fn pins_held(&self) -> usize {
            self.state.lock().unwrap().held.len()
        }

        fn set_down(&self, down: bool) {
            self.state.lock().unwrap().down = down;
        }

        fn refused(code: &str, message: String) -> ClientError {
            FrameError::Remote(ErrorInfo { kind: ErrorKind::Missing, code: code.into(), message })
                .into()
        }

        fn ensure(&self, view: View, commit: Oid) -> Result<SnapfsReply, ClientError> {
            // One at a time: the tree store has one writer.
            let mut state = self.state.lock().unwrap();
            let name = commit.to_string();
            let mut fetched = 0;
            let root_tree = if let Some(root) = state.imported.get(&commit) {
                *root
            } else {
                let known = self.git.output(
                    &self.source,
                    &["cat-file", "-e", &format!("{name}^{{commit}}")],
                    &[],
                );
                if !known.success() {
                    return Err(Self::refused(
                        "snapfs.unknown_commit",
                        format!("{name} is not in {}", self.source.display()),
                    ));
                }
                let repo = commit_of(&self.git, &self.source, &name);
                drop(import_trees(&self.git, &repo, &self.config.node_layout().trees()));
                state.imported.insert(commit, repo.root_tree);
                fetched = 1;
                repo.root_tree
            };
            let snapshot = SnapshotId { view, commit };
            let served = self.config.run_layout().snapshot(&snapshot);
            if std::fs::symlink_metadata(&served).is_err() {
                let lower = match state.ready.get(&commit) {
                    Some(dir) => dir.clone(),
                    None => {
                        let lower = self.lowers.join(view.to_string()).join(&name);
                        let repo = Repo { dir: self.source.clone(), commit, root_tree };
                        let trees =
                            TreeStore::open_read_only(&self.config.node_layout().trees()).unwrap();
                        plain_snapshot(&self.git, &repo, &trees.snapshot(), &lower, view);
                        lower
                    }
                };
                std::fs::create_dir_all(served.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(&lower, &served).unwrap();
            }
            let pin = state.next_pin;
            state.next_pin += 1;
            state.held.insert(pin);
            Ok(SnapfsReply::Snapshot {
                root_tree,
                net_requests: fetched,
                trees_fetched: fetched,
                pin,
            })
        }
    }

    impl SnapfsApi for DirSnapfs {
        fn call(
            &self,
            request: &SnapfsRequest,
            _timeout: Duration,
        ) -> Result<SnapfsReply, ClientError> {
            {
                let mut state = self.state.lock().unwrap();
                state.requests.push(request.clone());
                if state.down {
                    return Err(FrameError::Io(std::io::ErrorKind::ConnectionRefused.into()).into());
                }
            }
            match request {
                SnapfsRequest::Hello => Ok(SnapfsReply::Hello {
                    api_version: 1,
                    session: 1,
                    store_format: hr_store::FORMAT_VERSION,
                    fuse_minor: 44,
                    fuse_flags: SESSION_FLAGS,
                }),
                SnapfsRequest::EnsureSnapshot(ensure) => self.ensure(ensure.view, ensure.commit),
                SnapfsRequest::Unpin { pin } => {
                    self.state.lock().unwrap().held.remove(pin);
                    Ok(SnapfsReply::Done)
                }
                SnapfsRequest::PrefetchBlobs { .. } => {
                    Ok(SnapfsReply::Prefetched { net_requests: 0, blobs_fetched: 0, wire_bytes: 0 })
                }
                SnapfsRequest::Stats => {
                    Ok(SnapfsReply::Stats { processes: Vec::new(), gauges: BTreeMap::new() })
                }
                SnapfsRequest::Collect { .. } | SnapfsRequest::Drain => Err(Self::refused(
                    "snapfs.not_implemented",
                    "this stand-in collects and drains nothing".to_owned(),
                )),
            }
        }
    }

    /// One node on the VM: a volume, a node state directory and the built
    /// binaries. Dropping it unmounts and removes everything it made.
    struct Node {
        data: PathBuf,
        mounts: PathBuf,
        config: Config,
        config_file: PathBuf,
        view: View,
        /// Stock git as the worktrees' owner.
        git: Arc<Git>,
        /// Stock git as root.
        root_git: Git,
        before: MountTable,
        bins: PathBuf,
    }

    impl Drop for Node {
        fn drop(&mut self) {
            unmount_and_remove(&self.mounts, &self.data);
        }
    }

    impl Node {
        /// A node whose worktrees belong to `owner`, or `None` after
        /// printing why not.
        fn new(name: &str, owner: Option<(u32, u32)>) -> Option<Node> {
            let found = Privileges::detect();
            if let Some(why) = skip_unless(found.linux && found.root, "Linux and root") {
                println!("{why}");
                return None;
            }
            let bins = Path::new(env!("CARGO_BIN_EXE_hyperrepod")).parent().unwrap().to_path_buf();
            for binary in ["hr", "hr-fsmonitor"] {
                assert!(
                    bins.join(binary).is_file(),
                    "{binary} is not built beside the agent: run cargo build -p hr-cli -p hr-fsmonitor"
                );
            }
            let unique = format!("{name}-{}", std::process::id());
            let data = PathBuf::from(DATA).join(&unique);
            let mounts = PathBuf::from(format!("/tmp/hr-p9-background-{unique}"));
            unmount_and_remove(&mounts, &data);
            let before = MountTable::snapshot();
            std::fs::create_dir_all(&data).unwrap();
            std::fs::create_dir_all(&mounts).unwrap();

            // The default owner of the configuration; in a user
            // namespace of one identity, the one owner there is.
            let (uid, gid) =
                owner.unwrap_or_else(|| hr_testkit::privilege::owner_here((1000, 1000)));
            let view = View::current(Owner { uid, gid });
            let mut config = Config::default();
            config.node.state_dir = data.join("node");
            config.node.run_dir = mounts.join("run");
            config.node.slot_root = mounts.join("wt");
            config.node.bin_dir = data.join("bin");
            config.volume.path = data.join("volume");
            config.repo.owner_uid = uid;
            config.repo.owner_gid = gid;
            // The tests move a ref many times a second.
            config.mirror.fetch_min_interval_ms = 20;
            std::fs::create_dir_all(&config.node.state_dir).unwrap();
            std::fs::create_dir_all(&config.node.bin_dir).unwrap();
            std::fs::copy(bins.join("hr-fsmonitor"), config.node.bin_dir.join("hr-fsmonitor"))
                .unwrap();
            // What `hr` reads: where the agent's socket is.
            let config_file = data.join("config.toml");
            let toml = format!(
                "[node]\nstate_dir = \"{}\"\nrun_dir = \"{}\"\nslot_root = \"{}\"\nbin_dir = \"{}\"\n\
                 [volume]\npath = \"{}\"\n[repo]\nowner_uid = {uid}\nowner_gid = {gid}\n",
                config.node.state_dir.display(),
                config.node.run_dir.display(),
                config.node.slot_root.display(),
                config.node.bin_dir.display(),
                config.volume.path.display(),
            );
            std::fs::write(&config_file, toml).unwrap();
            Some(Node {
                data,
                mounts,
                config,
                config_file,
                view,
                git: Arc::new(Git::as_user(uid, gid)),
                root_git: Git::new(),
                before,
                bins,
            })
        }

        fn volume(&self) -> VolumeLayout {
            VolumeLayout::of_volume(&self.config.volume.path)
        }

        /// Run `hr` as the worktrees' owner.
        fn hr(&self, args: &[&str]) -> Output {
            Command::new(self.bins.join("hr"))
                .arg("--config")
                .arg(&self.config_file)
                .args(args)
                .current_dir("/")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .owner(self.view.uid, self.view.gid)
                .output()
                .unwrap()
        }

        /// Run `hr` as root: the node's own commands.
        fn hr_as_root(&self, args: &[&str]) -> Output {
            Command::new(self.bins.join("hr"))
                .arg("--config")
                .arg(&self.config_file)
                .args(args)
                .current_dir("/")
                .output()
                .unwrap()
        }

        /// Run `hr --json`; the command must succeed with one document.
        fn hr_json(&self, args: &[&str]) -> serde_json::Value {
            let mut all = vec!["--json"];
            all.extend_from_slice(args);
            let output = self.hr(&all);
            assert!(
                output.status.success(),
                "hr {args:?}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice(&output.stdout).unwrap()
        }

        /// `git status` in a worktree as its owner, through the hook:
        /// stdout and stderr.
        fn status(&self, worktree: &Path, env: &[(&str, OsString)]) -> (String, String) {
            let mut all = vec![("GIT_OPTIONAL_LOCKS", OsString::from("1"))];
            all.extend(env.iter().cloned());
            let output = self.git.output(worktree, &["status", "--porcelain=v2"], &all);
            assert!(output.success(), "{output:?}");
            (String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
        }

        /// Write a file in a worktree as its owner.
        fn write(&self, path: &Path, content: &str) {
            let script = "mkdir -p \"$(dirname \"$1\")\" && printf %s \"$2\" > \"$1\"";
            let output = Command::new("sh")
                .args(["-c", script, "sh"])
                .arg(path)
                .arg(content)
                .owner(self.view.uid, self.view.gid)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }

        /// Where `refs/remotes/origin/main` of the volume points.
        fn remote_main(&self) -> Option<Oid> {
            let common = self.volume().common_dir();
            let output = self.git.output(
                &common,
                &["rev-parse", "--verify", "--quiet", "refs/remotes/origin/main"],
                &[],
            );
            output
                .success()
                .then(|| String::from_utf8(output.stdout).unwrap().trim().parse().unwrap())
        }

        /// Wait until a worktree's directory is gone: its reap ended.
        fn wait_gone(&self, id: WorktreeId) {
            let dir = self.volume().worktree(id);
            until("the worktree is reaped", Duration::from_secs(60), || !dir.exists());
        }

        /// Nothing of the test may be left mounted.
        fn assert_no_mounts(&self) {
            let leaked: Vec<PathBuf> = self
                .before
                .leaked_since()
                .into_iter()
                .filter(|point| point.starts_with(&self.mounts))
                .collect();
            assert!(leaked.is_empty(), "mounts left: {leaked:?}");
        }
    }

    /// The upstream of the small tests: a work repository where commits
    /// are made and the bare repository the server's mirror URL names.
    struct Origin {
        work: PathBuf,
        bare: PathBuf,
        first: Repo,
    }

    impl Origin {
        fn new(node: &Node) -> Origin {
            let work = node.data.join("origin-work");
            let bare = node.data.join("origin.git");
            let first = small_repo(&node.root_git, &work);
            node.root_git
                .ok(&node.data, &["clone", "--quiet", "--bare", &text(&work), &text(&bare)]);
            Origin { work, bare, first }
        }

        /// One more commit on `main`, pushed to the bare repository.
        fn advance(&self, node: &Node, number: usize) -> Repo {
            std::fs::write(
                self.work.join(format!("src/gen_{number}.rs")),
                format!("pub fn gen_{number}() {{}}\n"),
            )
            .unwrap();
            node.root_git.ok(&self.work, &["add", "--all"]);
            node.root_git
                .ok(&self.work, &["commit", "--quiet", "--message", &format!("gen {number}")]);
            node.root_git
                .ok(&self.work, &["push", "--quiet", &text(&self.bare), "HEAD:refs/heads/main"]);
            commit_of(&node.root_git, &self.work, "HEAD")
        }
    }

    /// The agent of a node, in this process, with its seams.
    struct Stack {
        agent: Arc<Agent>,
        serving: JoinHandle<Result<(), hyperrepod::AgentError>>,
        background: Vec<JoinHandle<()>>,
        events: Arc<MemorySink>,
        counters: Arc<Counters>,
        trees: Arc<TreeStore>,
        socket: PathBuf,
    }

    /// A fake server over stores of its own.
    fn server(node: &Node) -> Arc<FakeUpstream> {
        let dir = node.data.join("server");
        Arc::new(FakeUpstream::new(
            Arc::new(TreeStore::open(&dir.join("trees")).unwrap()),
            Arc::new(BlobStore::open(&dir.join("blobs")).unwrap()),
        ))
    }

    impl Stack {
        /// Start as the binary does: recover, bind, undo a bake that was
        /// cut short, start the background threads when asked, serve.
        fn start(
            node: &Node,
            snapfs: &Arc<DirSnapfs>,
            upstream: &Arc<FakeUpstream>,
            background: bool,
        ) -> Stack {
            let config = node.config.clone();
            let events = Arc::new(MemorySink::default());
            let sink: Arc<dyn EventSink> = events.clone();
            let clock = Arc::new(SystemClock::new().unwrap());
            let counters = Arc::new(Counters::new());
            let mounter = Arc::new(KernelMounter);
            let trees = Arc::new(TreeStore::open_read_only(&config.node_layout().trees()).unwrap());
            let lifecycle = Lifecycle::new(Deps {
                config: config.clone(),
                mounter: mounter.clone(),
                git: Arc::new(hr_worktree::git::SystemGit::new(&config.repo.git)),
                trees: Arc::clone(&trees),
                clock: clock.clone(),
                counters: Arc::clone(&counters),
                events: lifecycle_events(Arc::clone(&sink)),
            });
            let probe = Arc::new(SystemProbe::new(&config, mounter, snapfs.clone()));
            let agent = Arc::new(Agent::new(AgentDeps {
                config,
                lifecycle,
                upstream: upstream.clone(),
                snapfs: snapfs.clone(),
                probe,
                clock,
                counters: Arc::clone(&counters),
                events: sink,
            }));
            agent.recover().unwrap();
            let listener = hyperrepod::socket::bind(&agent).unwrap();
            bake::discard_leftovers(&agent).unwrap();
            let mut threads = Vec::new();
            if background {
                type Body = fn(&Agent);
                let bodies: [(&str, Body); 5] = [
                    ("hr-refs", |agent| {
                        let _ = refs::watch(agent);
                    }),
                    ("hr-warm", |agent| {
                        let _ = refs::warm(agent);
                    }),
                    ("hr-mirror", mirror::run),
                    ("hr-reap", reaper::reap_worker),
                    ("hr-background", reaper::work),
                ];
                for (name, body) in bodies {
                    let agent = Arc::clone(&agent);
                    threads.push(
                        std::thread::Builder::new()
                            .name(name.to_owned())
                            .spawn(move || body(&agent))
                            .unwrap(),
                    );
                }
            }
            let serving = {
                let agent = Arc::clone(&agent);
                std::thread::spawn(move || hyperrepod::socket::serve(&agent, &listener))
            };
            Stack {
                agent,
                serving,
                background: threads,
                events,
                counters,
                trees,
                socket: node.config.run_layout().agent_socket(),
            }
        }

        /// Stop serving and end every background thread, as a shutdown
        /// request does. Worktrees stay mounted.
        fn stop(self) {
            self.agent.shut_down();
            hyperrepod::socket::wake(&self.socket);
            self.serving.join().unwrap().unwrap();
            for thread in self.background {
                thread.join().unwrap();
            }
            self.agent.drain_reaps();
            let _ = std::fs::remove_file(&self.socket);
        }

        fn events_of(&self, name: &str) -> Vec<Event> {
            self.events.events().into_iter().filter(|event| event.op == name).collect()
        }

        /// The `ref.event` events of one stage.
        fn stage(&self, stage: &str) -> Vec<Event> {
            self.events_of(op::REF_EVENT)
                .into_iter()
                .filter(|event| event.fields["stage"] == stage)
                .collect()
        }

        fn pinned_main(&self) -> Option<Oid> {
            refs::Pinned::of(&self.agent).commit_of(MAIN)
        }

        fn template(&self, view: View, commit: Oid) -> Option<Arc<Template>> {
            let lifecycle = &self.agent.deps().lifecycle;
            let key = TemplateKey { view, commit, env: lifecycle.template_env().unwrap().key() };
            lifecycle.templates().get(&key).unwrap()
        }

        /// A create as `peer`, in this process.
        fn create(&self, base: &str, peer: Peer) -> hr_api::control::CreateReply {
            let request = Request::Create(CreateRequest {
                base: base.to_owned(),
                branch: None,
                name: None,
                link: None,
            });
            match self.agent.handle(&request, peer) {
                Ok(Reply::Created(created)) => created,
                other => panic!("create at {base}: {other:?}"),
            }
        }

        fn remove(&self, id: WorktreeId, force: bool) -> Result<Reply, ErrorInfo> {
            self.agent.handle(
                &Request::Remove(RemoveRequest { worktree: WorktreeRef::Id(id), force }),
                ROOT,
            )
        }
    }

    fn step_names(event: &Event) -> Vec<&str> {
        event.steps.iter().map(|step| step.name.as_str()).collect()
    }

    fn steps_ms(event: &Event) -> String {
        event
            .steps
            .iter()
            .map(|step| format!("{}={:.1}", step.name, millis(step.dur_ns)))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// A worktree as `hr --json create` printed it: id and path.
    fn made(reply: &serde_json::Value) -> (WorktreeId, PathBuf) {
        let worktree = &reply["worktree"];
        (
            worktree["id"].as_str().unwrap().parse().unwrap(),
            PathBuf::from(worktree["path"].as_str().unwrap()),
        )
    }

    fn path_of(info: &WorktreeInfo) -> PathBuf {
        info.path.clone().unwrap()
    }

    // ---------------------------------------------------------------
    // The index of a delivered template against a bake by stock git.

    fn be32(bytes: &[u8], at: usize) -> usize {
        u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize
    }

    /// Git's variable-length integer: the value and the bytes it took.
    fn varint(data: &[u8]) -> (usize, usize) {
        let mut value = usize::from(data[0] & 0x7f);
        let mut used = 1;
        while data[used - 1] & 0x80 != 0 {
            value = ((value + 1) << 7) | usize::from(data[used] & 0x7f);
            used += 1;
        }
        (value, used)
    }

    /// The data of the untracked cache extension of an index: start and
    /// end. The extension is found by its signature at a place from
    /// which the chain of extensions ends exactly at the trailer.
    fn untracked_cache(index: &[u8]) -> (usize, usize) {
        let end = index.len() - 20;
        let chain_ends_at_trailer = |mut at: usize| {
            while at + 8 <= end {
                let signature = &index[at..at + 4];
                if !signature.iter().all(u8::is_ascii_alphanumeric) {
                    return false;
                }
                at += 8 + be32(index, at + 4);
            }
            at == end
        };
        let found = (12..end.saturating_sub(8))
            .filter(|at| &index[*at..*at + 4] == b"UNTR")
            .find(|at| chain_ends_at_trailer(*at))
            .expect("the index has no untracked cache");
        (found + 8, found + 8 + be32(index, found + 4))
    }

    /// Where the 36-byte stat records of an index's untracked cache
    /// start: the two of the exclude files, then one per directory git
    /// vouches for.
    fn untracked_stats(index: &[u8]) -> Vec<usize> {
        let (start, end) = untracked_cache(index);
        let skip_string =
            |at: usize| at + index[at..].iter().position(|byte| *byte == 0).unwrap() + 1;
        let mut at = start;
        let (ident, used) = varint(&index[at..]);
        at += used + ident;
        let mut stats = vec![at, at + 36];
        // Two stat records, the flags, two object ids, the ignore file
        // name.
        at += 36 + 36 + 4 + 20 + 20;
        at = skip_string(at);
        let (directories, used) = varint(&index[at..]);
        at += used;
        for _ in 0..directories {
            let (untracked, used) = varint(&index[at..]);
            at += used;
            let (_below, used) = varint(&index[at..]);
            at += used;
            for _ in 0..=untracked {
                at = skip_string(at);
            }
        }
        // Three bitmaps: valid, check-only, with an ignore file id. The
        // first says how many stat records follow.
        let mut valid = 0;
        for bitmap in 0..3 {
            let words = be32(index, at + 4);
            let word = |number: usize| {
                let at = at + 8 + number * 8;
                u64::from_be_bytes(index[at..at + 8].try_into().unwrap())
            };
            if bitmap == 0 {
                let mut number = 0;
                while number < words {
                    let header = word(number);
                    let (run, literals) = ((header >> 1) & 0xffff_ffff, (header >> 33) as usize);
                    if header & 1 == 1 {
                        valid += usize::try_from(run).unwrap() * 64;
                    }
                    for literal in 1..=literals {
                        valid += word(number + literal).count_ones() as usize;
                    }
                    number += 1 + literals;
                }
            }
            at += 8 + words * 8 + 4;
        }
        stats.extend((0..valid).map(|record| at + record * 36));
        assert!(at + valid * 36 <= end, "the untracked cache is not laid out as expected");
        stats
    }

    /// The fields of a stat record, in the order git stores them.
    const STAT_FIELDS: [&str; 9] =
        ["ctime_sec", "ctime_nsec", "mtime_sec", "mtime_nsec", "dev", "ino", "uid", "gid", "size"];

    /// How two indexes of one worktree differ.
    #[derive(Debug, Default)]
    struct IndexDiff {
        bytes: usize,
        /// Bytes that differ outside the stat records of the untracked
        /// cache: entries, cache tree, token, directory names.
        outside_stats: usize,
        stat_records: usize,
        /// Records that differ in a field other than the device, which
        /// INV-INDEX-EQUIV excludes.
        records_differing: usize,
        /// Records that differ in each field of [`STAT_FIELDS`].
        fields: [usize; 9],
        /// Which records differ in each field of [`STAT_FIELDS`], by
        /// their place in [`untracked_stats`].
        records: [Vec<usize>; 9],
    }

    impl IndexDiff {
        /// The records that differ in one field of [`STAT_FIELDS`].
        fn differing(&self, field: &str) -> &[usize] {
            &self.records[STAT_FIELDS.iter().position(|name| *name == field).unwrap()]
        }
    }

    /// Where the record of the worktree's root is among the stat
    /// records of the untracked cache: the first after the two of the
    /// exclude files, since git writes the directories from the root
    /// down (`check_delivery` asserts that it is the root's).
    const ROOT_RECORD: usize = 2;

    /// The inode number each stat record of an index holds, in the
    /// order of [`untracked_stats`]: git keeps 32 bits.
    fn record_inodes(index: &[u8]) -> Vec<u32> {
        let field = STAT_FIELDS.iter().position(|name| *name == "ino").unwrap();
        untracked_stats(index)
            .iter()
            .map(|start| {
                let at = start + field * 4;
                u32::from_be_bytes(index[at..at + 4].try_into().unwrap())
            })
            .collect()
    }

    fn compare_indexes(delivered: &[u8], stock: &[u8]) -> IndexDiff {
        assert_eq!(delivered.len(), stock.len(), "the two indexes differ in length");
        let stats = untracked_stats(delivered);
        assert_eq!(stats, untracked_stats(stock), "the untracked caches are laid out differently");
        let mut diff =
            IndexDiff { bytes: delivered.len(), stat_records: stats.len(), ..IndexDiff::default() };
        let mut in_stat = vec![false; delivered.len()];
        for (record, start) in stats.iter().enumerate() {
            in_stat[*start..*start + 36].fill(true);
            let mut any = false;
            for (field, name) in STAT_FIELDS.iter().enumerate() {
                let range = start + field * 4..start + field * 4 + 4;
                if delivered[range.clone()] != stock[range] {
                    diff.fields[field] += 1;
                    diff.records[field].push(record);
                    any |= *name != "dev";
                }
            }
            diff.records_differing += usize::from(any);
        }
        diff.outside_stats =
            (0..delivered.len()).filter(|at| !in_stat[*at] && delivered[*at] != stock[*at]).count();
        diff
    }

    /// The count git's trace reports for a key of the untracked cache.
    fn trace_count(trace: &Path, key: &str) -> Option<u64> {
        let text = std::fs::read_to_string(trace).ok()?;
        let needle = format!("\"key\":\"{key}\",\"value\":\"");
        let line = text.lines().find(|line| line.contains(&needle))?;
        let rest = &line[line.find(&needle)? + needle.len()..];
        rest[..rest.find('"')?].parse().ok()
    }

    /// INV-INDEX-EQUIV for a worktree that was just made from a baked
    /// template: its first status is clean, reads no directory and
    /// writes no index; and the index it was given equals, outside the
    /// stat records of directories, the index stock git writes when it
    /// bakes this worktree in place. Returns the difference.
    fn check_delivery(
        node: &Node,
        stack: &Stack,
        info: &WorktreeInfo,
        root_tree: &Oid,
    ) -> IndexDiff {
        let slot = path_of(info);
        let index_path = gitdir::index_path(&node.volume().gitdir(info.id));
        let delivered = std::fs::read(&index_path).unwrap();

        let trace = node.data.join(format!("trace-{}.json", info.id));
        std::fs::write(&trace, b"").unwrap();
        std::os::unix::fs::chown(&trace, Some(node.view.uid), Some(node.view.gid)).unwrap();
        let slash = stack.counters.get(Counter::HookAnswersSlash);
        let empty = stack.counters.get(Counter::HookAnswersEmpty);
        let (out, err) = node.status(
            &slot,
            &[
                ("GIT_TRACE2_EVENT", OsString::from(&trace)),
                ("GIT_TRACE2_EVENT_NESTING", OsString::from("10")),
            ],
        );
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        assert_eq!(stack.counters.get(Counter::HookErrors), 0);
        assert_eq!(
            stack.counters.get(Counter::HookAnswersSlash),
            slash,
            "the first answer was `/`"
        );
        assert_eq!(stack.counters.get(Counter::HookAnswersEmpty), empty + 1);
        assert_eq!(trace_count(&trace, "opendir"), Some(0), "the first status read directories");
        assert!(
            std::fs::read(&index_path).unwrap() == delivered,
            "the first status wrote the index"
        );
        let _ = std::fs::remove_file(&trace);

        // What stock git bakes for this worktree at its own slot: the
        // native index with its creation token, then one status with
        // the agent's bake answer.
        let native = template::native_index(
            &stack.trees.snapshot(),
            root_tree,
            info.view,
            &Token::creation(info.id),
        )
        .unwrap();
        template::write_index_file(&index_path, &native).unwrap();
        std::os::unix::fs::chown(&index_path, Some(node.view.uid), Some(node.view.gid)).unwrap();
        let (out, err) = {
            let _baking = stack.agent.begin_bake(info.id);
            node.status(&slot, &[])
        };
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        let stock = std::fs::read(&index_path).unwrap();
        let diff = compare_indexes(&delivered, &stock);
        assert_eq!(
            diff.outside_stats, 0,
            "a delivered template differs from a stock bake outside the directory stat records"
        );
        // The record `assert_upper_directories_only` takes for the
        // root's is the root's: stock git wrote the inode number the
        // kernel reports for the worktree's root into it, and into no
        // other directory's record.
        let root = std::fs::metadata(&slot).unwrap().ino();
        let holds_root: Vec<usize> = record_inodes(&stock)
            .iter()
            .enumerate()
            .skip(ROOT_RECORD)
            .filter(|(_, inode)| u64::from(**inode) == root & 0xffff_ffff)
            .map(|(record, _)| record)
            .collect();
        assert_eq!(
            holds_root,
            [ROOT_RECORD],
            "the directory records of a stock bake that hold the root's inode number {root}"
        );
        // And that number is the one of this worktree's upper directory:
        // the layers of the overlay are on one file system here.
        assert_eq!(
            root,
            std::fs::metadata(node.volume().upper(info.id)).unwrap().ino(),
            "the root of the worktree does not report the inode number of its upper directory"
        );
        diff
    }

    /// What a delivered template may differ in from a stock bake of the
    /// same worktree: the times of the directories that worktree's own
    /// upper holds, which are its root and the `top_level` directories
    /// creation makes there, and the inode number of the root. A
    /// template is baked in another worktree, whose upper made its own.
    /// Git does not read these records while the hook vouches for the
    /// tree (the first status above read no directory), and reads the
    /// directory again when it compares them and they differ, so a
    /// difference costs a listing and never an answer.
    ///
    /// The root's inode number is the one of the worktree's upper
    /// directory (`check_delivery` asserts it), and an upper belongs to
    /// one worktree. The root has the number its template was baked
    /// with only when the file system gave the new upper the number
    /// that the template worktree's upper had freed. This rule once
    /// said that the inode never differs, which held by that reuse; of
    /// two worktrees that exist at once, at most one has that number
    /// (Q-GIT-7).
    ///
    /// Never the inode of another directory, the owner or the size, and
    /// the modification time of the root alone. The device is not
    /// counted, as INV-INDEX-EQUIV excludes it and git never compares
    /// it: an overlay's is its mount's, so it differs in the record of
    /// every directory or of none.
    fn assert_upper_directories_only(diff: &IndexDiff, top_level: usize) {
        assert!(
            diff.records_differing <= 1 + top_level,
            "{} stat records differ, more than the root and {top_level} directories",
            diff.records_differing
        );
        for field in ["uid", "gid", "size"] {
            assert!(
                diff.differing(field).is_empty(),
                "stat records differ in {field}: {:?}",
                diff.differing(field)
            );
        }
        // The inode number and the modification time: the root's alone.
        // Its modification time changes when creation makes the
        // directories below it.
        for field in ["ino", "mtime_sec", "mtime_nsec"] {
            assert!(
                diff.differing(field).iter().all(|record| *record == ROOT_RECORD),
                "stat records other than the root's differ in {field}: {:?}",
                diff.differing(field)
            );
        }
        // The device: in every directory's record or in none, and never
        // in the two of the exclude files, which are not in the overlay.
        let device = diff.differing("dev");
        assert!(
            device.is_empty() || device.iter().copied().eq(ROOT_RECORD..diff.stat_records),
            "the device differs in the records {device:?} of {}",
            diff.stat_records
        );
    }

    // ---------------------------------------------------------------

    /// T52: the node mirror by stock git, and the alternates of the
    /// common dir (INV-HISTORY-COMPLETE, B-MIRROR-PACKS).
    #[test]
    fn the_node_mirror_is_fetched_and_repacked_by_stock_git() {
        let Some(node) = Node::new("mirror", None) else { return };
        let origin = Origin::new(&node);
        let upstream = server(&node);
        upstream.set_mirror_url(&text(&origin.bare));
        let snapfs = Arc::new(DirSnapfs::new(
            &node.config,
            &origin.work,
            Git::new(),
            &node.data.join("lower"),
        ));
        let stack = Stack::start(&node, &snapfs, &upstream, false);
        let agent = &stack.agent;
        let mirror_dir = node.config.node_layout().mirror();
        let threshold = node.config.mirror.repack_above_packs;
        let clean = |dir: &Path, git: &Git| {
            let fsck = git.output(dir, &["fsck", "--connectivity-only"], &[]);
            assert!(fsck.success(), "{fsck:?}");
            let said = String::from_utf8_lossy(&fsck.stderr).into_owned()
                + &String::from_utf8_lossy(&fsck.stdout);
            assert!(!said.contains("missing") && !said.contains("broken"), "{said}");
            assert!(!dir.join("shallow").exists());
            let promisor =
                git.output(dir, &["config", "--get-regexp", "promisor|partialclone"], &[]);
            assert!(promisor.stdout.is_empty(), "{promisor:?}");
        };

        // A fresh node has no mirror. The first pass asks the server
        // for the URL, makes the mirror with stock git and fetches.
        assert!(!mirror_dir.exists());
        assert!(!mirror::holds(agent, &origin.first.commit).unwrap());
        let started = Instant::now();
        let first = mirror::upkeep(agent).unwrap();
        println!(
            "RESULT mirror.first_fetch ms={:.1} packs={} load={}",
            started.elapsed().as_secs_f64() * 1e3,
            first.packs,
            load_average()
        );
        assert_eq!((first.fetched, first.repacked, first.packs), (true, false, 1));
        assert!(matches!(upstream.calls()[0], Call::Resolve(_)));
        assert!(mirror::holds(agent, &origin.first.commit).unwrap());
        assert_eq!(
            node.root_git.text(&mirror_dir, &["rev-parse", "refs/heads/main"]),
            origin.first.commit.to_string()
        );
        clean(&mirror_dir, &node.root_git);

        // The common dir of the volume reaches history through its
        // alternates, as the worktrees' owner, and has no remote-tracking
        // ref of its own making yet.
        let common = node.volume().common_dir();
        let alternates = std::fs::read_to_string(common.join("objects/info/alternates")).unwrap();
        assert_eq!(alternates.trim_end(), text(&mirror_dir.join("objects")));
        let commit = format!("{}^{{commit}}", origin.first.commit);
        assert!(node.git.output(&common, &["cat-file", "-e", &commit], &[]).success());
        clean(&common, &node.git);

        // Many pushes, one pass after each: every fetch leaves one pack,
        // and a pass that finds more than the threshold repacks.
        let rounds = knob("HR_P9_MIRROR_ROUNDS", 40);
        let (mut max_after, mut repacks) = (0, 0);
        for round in 0..rounds {
            let last = origin.advance(&node, round);
            std::thread::sleep(Duration::from_millis(node.config.mirror.fetch_min_interval_ms));
            let before = mirror::packs(agent);
            let pass = mirror::upkeep(agent).unwrap();
            assert!(pass.fetched, "round {round}: the fetch was not due");
            assert!(mirror::holds(agent, &last.commit).unwrap());
            if pass.repacked {
                repacks += 1;
                assert!(pass.packs < before + 1, "round {round}: a repack merged nothing");
            } else {
                assert_eq!(pass.packs, before + 1, "round {round}: one fetch, one pack");
            }
            assert!(pass.packs <= threshold, "round {round}: {} packs", pass.packs);
            max_after = max_after.max(pass.packs);
        }
        println!(
            "RESULT mirror.packs rounds={rounds} threshold={threshold} max_after_a_pass={max_after} \
             final={} repacks={repacks} load={}",
            mirror::packs(agent),
            load_average()
        );
        clean(&mirror_dir, &node.root_git);
        clean(&common, &node.git);
        // Nothing was lost by a repack: the first commit and the last.
        assert!(mirror::holds(agent, &origin.first.commit).unwrap());
        let Ok(Reply::Stats(stats)) = agent.handle(&Request::Stats, ROOT) else {
            panic!("no stats");
        };
        assert_eq!(stats.gauges["mirror.packs"], u64::from(mirror::packs(agent)));

        // A create waits for history: a commit that was pushed a moment
        // ago is fetched within the bound.
        let pushed = origin.advance(&node, rounds);
        assert!(!mirror::holds(agent, &pushed.commit).unwrap());
        let started = Instant::now();
        mirror::ensure_commit(agent, &pushed.commit, Duration::from_secs(10)).unwrap();
        println!(
            "RESULT mirror.ensure_commit ms={:.1} load={}",
            started.elapsed().as_secs_f64() * 1e3,
            load_average()
        );
        assert!(mirror::holds(agent, &pushed.commit).unwrap());

        // A commit the server does not have: neither the ref fetch nor a
        // fetch by id brings it, and the wait ends at its bound with
        // git's reason.
        node.root_git.ok(&origin.work, &["checkout", "--quiet", "-b", "side"]);
        std::fs::write(origin.work.join("side.txt"), "no ref reaches this\n").unwrap();
        node.root_git.ok(&origin.work, &["add", "--all"]);
        node.root_git.ok(&origin.work, &["commit", "--quiet", "--message", "side"]);
        let orphan = commit_of(&node.root_git, &origin.work, "HEAD");
        node.root_git.ok(&origin.work, &["checkout", "--quiet", "main"]);
        let started = Instant::now();
        let absent =
            mirror::ensure_commit(agent, &orphan.commit, Duration::from_millis(1_500)).unwrap_err();
        let waited = started.elapsed();
        assert_eq!(hr_common::error::Classify::code(&absent), "agent.history_absent");
        assert!(absent.to_string().contains("not our ref"), "{absent}");
        assert!(
            waited >= Duration::from_millis(1_400) && waited < Duration::from_secs(8),
            "waited {waited:?} for a bound of 1.5 s"
        );
        assert!(!mirror::holds(agent, &orphan.commit).unwrap());
        // The server has it now, and no ref of the server reaches it (a
        // base whose branch was deleted upstream): the ref fetch still
        // does not bring it, the fetch by id does.
        let bare = text(&origin.bare);
        node.root_git.ok(&origin.work, &["push", "--quiet", &bare, "side:refs/heads/side"]);
        node.root_git.ok(&origin.bare, &["update-ref", "-d", "refs/heads/side"]);
        let by_id = |stack: &Stack| {
            stack
                .events_of(op::MIRROR_UPKEEP)
                .iter()
                .filter(|event| event.fields["action"] == "fetch_by_id")
                .filter(|event| event.outcome == Outcome::Ok)
                .count()
        };
        assert_eq!(by_id(&stack), 0);
        mirror::ensure_commit(agent, &orphan.commit, Duration::from_secs(10)).unwrap();
        assert!(mirror::holds(agent, &orphan.commit).unwrap());
        assert_eq!(by_id(&stack), 1);
        clean(&mirror_dir, &node.root_git);

        // Every git call in the mirror left an event with its pack count.
        let upkeep = stack.events_of(op::MIRROR_UPKEEP);
        let actions =
            |action: &str| upkeep.iter().filter(|event| event.fields["action"] == action).count();
        assert!(actions("fetch") >= rounds + 2);
        assert_eq!(actions("repack"), repacks);
        assert!(actions("fetch_by_id") >= 2);
        assert!(upkeep.iter().any(|event| event.outcome == Outcome::Error));
        stack.stop();

        // The `hyperrepod` binary over the same node, with the URL in its
        // configuration: its upkeep thread fetches at start with no
        // server to ask and no snapfs, and a shutdown request ends the
        // process with its background threads.
        let newest = origin.advance(&node, rounds + 1);
        let config_file = node.data.join("daemon.toml");
        let toml = std::fs::read_to_string(&node.config_file).unwrap()
            + &format!("[mirror]\nurl = \"{bare}\"\nfetch_min_interval_ms = 20\n");
        std::fs::write(&config_file, toml).unwrap();
        let log = std::fs::File::create(node.data.join("hyperrepod.log")).unwrap();
        let mut daemon = Command::new(node.bins.join("hyperrepod"))
            .arg("--config")
            .arg(&config_file)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let socket = node.config.run_layout().agent_socket();
        let call = |request: &Request| {
            AgentClient::connect(&socket, Some(Duration::from_secs(5)))
                .and_then(|mut client| client.call(request))
        };
        let daemon_log =
            || std::fs::read_to_string(node.data.join("hyperrepod.log")).unwrap_or_default();
        let deadline = Instant::now() + Duration::from_secs(60);
        while call(&Request::Hello).is_err() {
            assert!(
                Instant::now() < deadline && daemon.try_wait().unwrap().is_none(),
                "hyperrepod did not start: {}",
                daemon_log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let main_of_mirror = || {
            let output = node.root_git.output(&mirror_dir, &["rev-parse", "refs/heads/main"], &[]);
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        until("the binary's upkeep thread fetched the mirror", Duration::from_secs(60), || {
            main_of_mirror() == newest.commit.to_string()
        });
        clean(&mirror_dir, &node.root_git);
        assert!(matches!(call(&Request::Shutdown), Ok(Reply::Done)), "{}", daemon_log());
        let deadline = Instant::now() + Duration::from_secs(60);
        let exit = loop {
            if let Some(status) = daemon.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                daemon.kill().unwrap();
                panic!("hyperrepod did not stop after a shutdown request: {}", daemon_log());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(exit.success(), "{exit:?}: {}", daemon_log());
        node.assert_no_mounts();
    }

    /// Section 10.4, "Agent start on a fresh node" and "Create at a live
    /// commit", with the threads of the binary; then ref moves, a burst,
    /// removals through the reap worker, and a restart.
    #[test]
    fn a_fresh_node_makes_its_pinned_ref_creatable_then_warm() {
        let Some(node) = Node::new("refs", None) else { return };
        let origin = Origin::new(&node);
        let upstream = server(&node);
        upstream.set_mirror_url(&text(&origin.bare));
        let first = origin.first.clone();
        upstream.set_ref(MAIN, first.commit, first.root_tree);
        let snapfs = Arc::new(DirSnapfs::new(
            &node.config,
            &origin.work,
            Git::new(),
            &node.data.join("lower"),
        ));
        let long = Duration::from_secs(60);

        // Empty state directory, empty volume.
        let started = Instant::now();
        let stack = Stack::start(&node, &snapfs, &upstream, true);
        assert_eq!(stack.agent.tier(), TierState::Ready(machine_tier()));
        until("the pinned ref is creatable", long, || stack.pinned_main() == Some(first.commit));
        let creatable = started.elapsed();
        until("the pinned commit has its template", long, || {
            stack.template(node.view, first.commit).is_some()
        });
        until("stage B has ended", long, || !stack.stage("warm").is_empty());
        let warm = started.elapsed();

        // Stage A, in order, with stock git: the mirror holds the commit,
        // the snapshot was asked for once and its pin released, the
        // remote-tracking ref is in the common dir.
        let stage_a = stack.stage("creatable");
        assert_eq!(stage_a.len(), 1, "{stage_a:?}");
        assert_eq!(stage_a[0].outcome, Outcome::Ok);
        assert_eq!(step_names(&stage_a[0]), ["mirror", "snapshot", "refs"]);
        assert!(mirror::holds(&stack.agent, &first.commit).unwrap());
        assert_eq!(node.remote_main(), Some(first.commit));
        // Stage B: blobs, the walk, the bake.
        let stage_b = stack.stage("warm");
        assert_eq!(stage_b[0].outcome, Outcome::Ok, "{:?}", stage_b[0]);
        assert_eq!(step_names(&stage_b[0]), ["blobs", "prewarm", "template"]);
        let walks = stack.events_of(op::PREWARM);
        assert_eq!(walks.len(), 1);
        // The fixture: eleven entries in seven directories.
        assert_eq!(walks[0].fields["directories"], 7);
        assert_eq!(walks[0].fields["files"], 11);
        let bakes = stack.events_of(op::TEMPLATE_BAKE);
        assert_eq!(bakes.len(), 1);
        assert_eq!(step_names(&bakes[0]), ["create", "status", "store", "remove"]);
        println!(
            "RESULT fresh_node small fixture: creatable_ms={:.1} warm_ms={:.1} stage_a[{}] \
             stage_b[{}] bake[{}] load={}",
            creatable.as_secs_f64() * 1e3,
            warm.as_secs_f64() * 1e3,
            steps_ms(&stage_a[0]),
            steps_ms(&stage_b[0]),
            steps_ms(&bakes[0]),
            load_average()
        );
        // The template worktree is gone, with its mount and its record.
        until("the template worktree is reaped", long, || {
            stack.agent.deps().lifecycle.list().unwrap().is_empty()
        });
        assert!(
            !node
                .before
                .leaked_since()
                .iter()
                .any(|point| point.starts_with(&node.config.node.slot_root))
        );
        assert_eq!(snapfs.pins_held(), 0);
        let ensures = |snapfs: &DirSnapfs| {
            snapfs
                .requests()
                .iter()
                .filter(|request| matches!(request, SnapfsRequest::EnsureSnapshot(_)))
                .count()
        };
        assert_eq!(ensures(&snapfs), 1);
        // The cursor of the event that was replayed after the resolve.
        until("the cursor is stored", long, || refs::stored_cursor(&stack.agent) == 1);
        // The leases of the node were renewed: the pinned commit is one.
        until("a lease names the pinned commit", long, || {
            upstream
                .calls()
                .iter()
                .any(|call| matches!(call, Call::Lease(commits) if commits.contains(&first.commit)))
        });

        // Create at a live commit: memory only. No call to the server,
        // none to snapfs, the template is delivered, and the first
        // status is clean through the hook.
        let resolves = |upstream: &FakeUpstream| {
            upstream.calls().iter().filter(|call| matches!(call, Call::Resolve(_))).count()
        };
        let (server_calls, snapfs_calls) = (resolves(&upstream), snapfs.requests().len());
        let one = node.hr_json(&["create", "--base", "main", "one"]);
        let (one_id, one_path) = made(&one);
        assert_eq!(one["template_hit"], true);
        assert_eq!(one["net_requests"], 0);
        assert_eq!(one["worktree"]["base"], first.commit.to_string());
        assert_eq!(resolves(&upstream), server_calls);
        assert_eq!(snapfs.requests().len(), snapfs_calls);
        let (out, err) = node.status(&one_path, &[]);
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        assert_eq!(stack.counters.get(Counter::HookAnswersSlash), 0);
        assert_eq!(stack.counters.get(Counter::HookErrors), 0);

        // Work in it, with stock git. A guarded removal refuses it.
        node.write(&one_path.join("src/new.rs"), "pub fn new() {}\n");
        let (out, _) = node.status(&one_path, &[]);
        assert!(out.ends_with("src/new.rs\n") && out.lines().count() == 1, "{out}");
        node.git.ok(&one_path, &["add", "--all"]);
        node.git.ok(&one_path, &["commit", "--quiet", "--message", "work"]);
        let refused = node.hr(&["remove", "one"]);
        assert_eq!(refused.status.code(), Some(3), "{refused:?}");

        // A clean worktree at the pinned commit is pushed work by the
        // ref the watch wrote: the guard lets it go, and the reap worker
        // finishes the removal after the reply.
        let two = node.hr_json(&["create", "--base", "main", "two"]);
        let (two_id, _) = made(&two);
        let removed = node.hr(&["remove", "two"]);
        assert!(removed.status.success(), "{removed:?}");
        node.wait_gone(two_id);
        until("the reap left its event", long, || {
            stack.events_of(op::WORKTREE_REAP).iter().any(|event| {
                event.worktree.as_deref() == Some(two_id.to_string().as_str())
                    && event.outcome == Outcome::Ok
            })
        });
        assert_eq!(stack.agent.reaps_queued(), 0);

        // The ref moves. Stage A makes the new commit creatable: a create
        // at the ref is at the new commit at once, before it is warm.
        let second = origin.advance(&node, 1);
        let moved = Instant::now();
        upstream.set_ref(MAIN, second.commit, second.root_tree);
        until("the second commit is creatable", long, || {
            stack.pinned_main() == Some(second.commit)
        });
        let creatable = moved.elapsed();
        let early = stack.create("main", owner_peer(node.view));
        assert_eq!((early.worktree.base, early.net_requests), (second.commit, 0));
        until("the second commit has its template", long, || {
            stack.template(node.view, second.commit).is_some()
        });
        let warm = moved.elapsed();
        assert_eq!(node.remote_main(), Some(second.commit));
        let stage_a = stack.stage("creatable").pop().unwrap();
        println!(
            "RESULT ref_move small fixture: creatable_ms={:.1} warm_ms={:.1} stage_a[{}] \
             template_hit_before_warm={} load={}",
            creatable.as_secs_f64() * 1e3,
            warm.as_secs_f64() * 1e3,
            steps_ms(&stage_a),
            early.template_hit,
            load_average()
        );
        // The worktree at the old commit is untouched by the move.
        assert_eq!(node.git.text(&one_path, &["rev-parse", "HEAD^"]), first.commit.to_string());
        let (out, err) = node.status(&one_path, &[]);
        assert_eq!((out.as_str(), err.as_str()), ("", ""));

        // A burst of pushes: every commit becomes creatable in order,
        // the ref never goes back, and stage B warms fewer commits than
        // were pushed or as many, ending with the newest.
        let burst = knob("HR_P9_EVENTS", 6);
        let bakes_before = stack.counters.get(Counter::TemplateBakes);
        let mut commits = Vec::new();
        for number in 0..burst {
            let next = origin.advance(&node, 100 + number);
            upstream.set_ref(MAIN, next.commit, next.root_tree);
            commits.push(next);
        }
        let newest = commits.last().unwrap().clone();
        until("the newest commit is creatable", long, || {
            stack.pinned_main() == Some(newest.commit)
        });
        until("the newest commit has its template", long, || {
            stack.template(node.view, newest.commit).is_some()
        });
        let order: Vec<String> = stack
            .stage("creatable")
            .iter()
            .filter(|event| event.outcome == Outcome::Ok)
            .filter_map(|event| event.commit.clone())
            .collect();
        let pushed: Vec<String> = commits.iter().map(|repo| repo.commit.to_string()).collect();
        assert_eq!(order[order.len() - burst..], pushed[..], "stage A ran out of order");
        assert_eq!(node.remote_main(), Some(newest.commit));
        let baked = stack.counters.get(Counter::TemplateBakes) - bakes_before;
        assert!(baked >= 1 && baked <= burst as u64, "{baked} bakes for {burst} pushes");
        println!(
            "RESULT burst pushes={burst} bakes={baked} failures={}",
            stack.counters.get(Counter::TemplateBakeFailures)
        );
        assert_eq!(snapfs.pins_held(), 0);
        let cursor = refs::stored_cursor(&stack.agent);
        assert!(cursor >= 2 + burst as u64, "cursor {cursor}");

        // A restart: start is recovery. The watch resolves the ref
        // afresh, finds the mirror, the snapshot and the template there,
        // and bakes nothing; the worktrees are as they were.
        let early_path = path_of(&early.worktree);
        stack.stop();
        let stack = Stack::start(&node, &snapfs, &upstream, true);
        until("the pinned ref is known again", long, || stack.pinned_main() == Some(newest.commit));
        until("stage B has ended", long, || !stack.stage("warm").is_empty());
        assert_eq!(stack.stage("warm")[0].outcome, Outcome::Ok);
        assert_eq!(stack.counters.get(Counter::TemplateBakes), 0);
        assert!(refs::stored_cursor(&stack.agent) >= cursor);
        let (out, err) = node.status(&one_path, &[]);
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        let (out, err) = node.status(&early_path, &[]);
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        let again = node.hr_json(&["create", "--base", "main", "three"]);
        assert_eq!(again["template_hit"], true);
        assert_eq!(again["worktree"]["base"], newest.commit.to_string());

        // Everything goes; the reap worker deletes what was answered.
        for record in stack.agent.deps().lifecycle.list().unwrap() {
            stack.remove(record.id, true).unwrap();
        }
        node.wait_gone(one_id);
        until("every removal is finished", long, || {
            stack.agent.deps().lifecycle.list().unwrap().is_empty()
        });
        stack.stop();
        node.assert_no_mounts();
    }

    /// The bake through the agent on a real overlay (INV-INDEX-EQUIV),
    /// `hr prefetch`, the bake a create asks for, and a bake that was
    /// cut short.
    #[test]
    fn a_baked_template_is_delivered_as_stock_git_would_have_written_it() {
        let Some(mut node) = Node::new("bake", None) else { return };
        // No ref is pinned: every commit comes by a request.
        node.config.repo.pinned_refs = Vec::new();
        let origin = Origin::new(&node);
        let upstream = server(&node);
        upstream.set_mirror_url(&text(&origin.bare));
        let first = origin.first.clone();
        upstream.set_ref(MAIN, first.commit, first.root_tree);
        let snapfs = Arc::new(DirSnapfs::new(
            &node.config,
            &origin.work,
            Git::new(),
            &node.data.join("lower"),
        ));
        let stack = Stack::start(&node, &snapfs, &upstream, true);
        let owner = owner_peer(node.view);
        let long = Duration::from_secs(60);

        // `hr prefetch --blobs --prewarm --template`: root's to ask. The
        // commit is fetched into the mirror, made mountable, walked and
        // baked, and its pin is released.
        // In a user namespace of one identity the owner is the root of
        // the namespace: there is no other user to refuse.
        match hr_testkit::privilege::skip_in_one_identity(
            "a user who is not root, to be refused a root-only request",
        ) {
            Some(why) => println!("{why}"),
            None => {
                let refused = node.hr(&["prefetch", "main", "--template"]);
                assert_eq!(refused.status.code(), Some(3), "{refused:?}");
            }
        }
        let prefetched =
            node.hr_as_root(&["--json", "prefetch", "main", "--blobs", "--prewarm", "--template"]);
        assert!(prefetched.status.success(), "{prefetched:?}");
        let prefetched: serde_json::Value = serde_json::from_slice(&prefetched.stdout).unwrap();
        assert_eq!(prefetched["commit"], first.commit.to_string());
        assert_eq!(
            (prefetched["prewarmed"].as_bool(), prefetched["template"].as_bool()),
            (Some(true), Some(true))
        );
        assert!(mirror::holds(&stack.agent, &first.commit).unwrap());
        assert!(stack.template(node.view, first.commit).is_some());
        assert_eq!(snapfs.pins_held(), 0);
        assert!(stack.agent.deps().lifecycle.list().unwrap().is_empty());
        assert_eq!(stack.counters.get(Counter::TemplateBakes), 1);

        // A worktree made from it, and INV-INDEX-EQUIV.
        let made_from = stack.create(&first.commit.to_string(), owner);
        assert!(made_from.template_hit);
        let diff = check_delivery(&node, &stack, &made_from.worktree, &first.root_tree);
        println!(
            "RESULT index_equiv small fixture: index_bytes={} bytes_differing_outside_stat_records=0 \
             stat_records={} records_differing={} by_field={:?}",
            diff.bytes,
            diff.stat_records,
            diff.records_differing,
            STAT_FIELDS
                .iter()
                .zip(diff.fields)
                .filter(|(_, count)| *count != 0)
                .collect::<Vec<_>>()
        );
        assert_upper_directories_only(&diff, 3);

        // A second worktree from the same template, made while the
        // first exists. The two uppers are two directories of one file
        // system, so at most one of the two roots has the inode number
        // the template was baked with: the root's record of at least
        // one differs from a stock bake in its inode, whoever else
        // writes on the volume, and in nothing else that the first may
        // not differ in.
        let again = stack.create(&first.commit.to_string(), owner);
        assert!(again.template_hit);
        let diff_again = check_delivery(&node, &stack, &again.worktree, &first.root_tree);
        assert_upper_directories_only(&diff_again, 3);
        let roots_differing = [&diff, &diff_again]
            .iter()
            .filter(|diff| diff.differing("ino") == [ROOT_RECORD])
            .count();
        println!(
            "RESULT index_equiv small fixture, two worktrees of one template: \
             root_inode_differs_from_the_template_in={roots_differing} of 2, the second \
             records_differing={} by_field={:?}",
            diff_again.records_differing,
            STAT_FIELDS
                .iter()
                .zip(diff_again.fields)
                .filter(|(_, count)| *count != 0)
                .collect::<Vec<_>>()
        );
        assert!(
            roots_differing >= 1,
            "the roots of two worktrees that exist at once both have the template's inode number"
        );
        stack.remove(again.worktree.id, true).unwrap();
        node.wait_gone(again.worktree.id);

        // A create at a commit that has no template writes the native
        // index and asks the background worker for the bake; the next
        // create gets the template.
        let second = origin.advance(&node, 1);
        upstream.set_commit(second.commit, second.root_tree);
        let without = stack.create(&second.commit.to_string(), owner);
        assert!(!without.template_hit);
        assert_eq!(without.net_requests, 2);
        until("the worker baked the template", long, || {
            stack.template(node.view, second.commit).is_some()
        });
        until("the template worktree is gone", long, || {
            stack.agent.deps().lifecycle.list().unwrap().len() == 2
        });
        let with = stack.create(&second.commit.to_string(), owner);
        assert!(with.template_hit);
        assert_eq!(with.net_requests, 0);
        check_delivery(&node, &stack, &with.worktree, &second.root_tree);
        // The worktree that was made without one is as clean as the
        // other, and its work is its own.
        let (out, err) = node.status(&path_of(&without.worktree), &[]);
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        assert_eq!(snapfs.pins_held(), 0);

        // A bake whose status is not empty stores nothing: here the
        // snapshot holds a file the commit does not have, which git finds
        // when it lists the directories for the untracked cache. (A
        // changed file it would not find: every entry of a new index is
        // vouched for, which is what an immutable snapshot allows.)
        let third = origin.advance(&node, 2);
        upstream.set_commit(third.commit, third.root_tree);
        let snapshot = SnapshotId { view: node.view, commit: third.commit };
        let ensured = snapfs.ensure(node.view, third.commit).unwrap();
        assert!(matches!(ensured, SnapfsReply::Snapshot { .. }));
        stack.agent.deps().lifecycle.deps().trees.refresh().unwrap();
        mirror::ensure_commit(&stack.agent, &third.commit, Duration::from_secs(10)).unwrap();
        let served = node.config.run_layout().snapshot(&snapshot);
        std::fs::write(served.join("stray.txt"), "not in the commit\n").unwrap();
        let failures = stack.counters.get(Counter::TemplateBakeFailures);
        let failed = bake::bake(&stack.agent, &snapshot, &third.root_tree).unwrap_err();
        assert_eq!(hr_common::error::Classify::code(&failed), "agent.bake_failed");
        assert_eq!(stack.counters.get(Counter::TemplateBakeFailures), failures + 1);
        assert!(stack.template(node.view, third.commit).is_none());
        until("the failed bake left no worktree", long, || {
            stack.agent.deps().lifecycle.list().unwrap().len() == 3
        });

        // A bake that was cut short: an agent stops with a marked
        // template worktree mounted. The next start removes it before
        // anything else runs.
        let lifecycle = &stack.agent.deps().lifecycle;
        let left = lifecycle
            .create(&CreateSpec {
                tier: machine_tier(),
                snapshot: SnapshotId { view: node.view, commit: first.commit },
                root_tree: first.root_tree,
                branch: None,
                name: None,
                link: None,
            })
            .unwrap()
            .record;
        std::fs::write(node.volume().worktree(left.id).join("baking"), b"").unwrap();
        let left_slot = lifecycle.slot_path(left.slot.unwrap());
        assert!(left_slot.join("README.md").is_file());
        stack.stop();
        let stack = Stack::start(&node, &snapfs, &upstream, true);
        node.wait_gone(left.id);
        assert!(!left_slot.join("README.md").exists());
        assert_eq!(stack.agent.deps().lifecycle.list().unwrap().len(), 3);

        // `hr detach`: nothing of the node is mounted from the volume
        // when it returns, and the background work mounts nothing there
        // until the volume is used again. A bake that is asked for in
        // between is refused before it makes a worktree.
        std::fs::remove_file(served.join("stray.txt")).unwrap();
        let overlays = || {
            node.before
                .leaked_since()
                .into_iter()
                .filter(|point| point.starts_with(&node.config.node.slot_root))
                .count()
        };
        assert_eq!(overlays(), 3);
        let detached = node.hr_as_root(&["detach"]);
        assert!(detached.status.success(), "{detached:?}");
        assert!(stack.agent.is_detached());
        let refused = bake::bake(&stack.agent, &snapshot, &third.root_tree).unwrap_err();
        assert_eq!(hr_common::error::Classify::code(&refused), "agent.detached");
        // Longer than the reap worker's idle second: it leaves the
        // volume alone too.
        std::thread::sleep(Duration::from_millis(1_500));
        assert_eq!(overlays(), 0);
        assert!(stack.agent.is_detached());
        let attached = node.hr_as_root(&["attach"]);
        assert!(attached.status.success(), "{attached:?}");
        assert_eq!(overlays(), 3);
        assert!(bake::bake(&stack.agent, &snapshot, &third.root_tree).unwrap());
        assert!(stack.template(node.view, third.commit).is_some());
        assert_eq!(overlays(), 3);

        for record in stack.agent.deps().lifecycle.list().unwrap() {
            stack.remove(record.id, true).unwrap();
        }
        until("every removal is finished", long, || {
            stack.agent.deps().lifecycle.list().unwrap().is_empty()
        });
        stack.stop();
        node.assert_no_mounts();
    }

    /// The reap worker on real overlays: a removal that an agent
    /// answered and did not finish, a busy worktree that is condemned
    /// and deleted when its user is gone, and a reap that must wait.
    #[test]
    fn removals_are_finished_by_the_reap_worker_and_by_the_next_start() {
        let Some(mut node) = Node::new("reap", None) else { return };
        node.config.repo.pinned_refs = Vec::new();
        let origin = Origin::new(&node);
        let upstream = server(&node);
        upstream.set_mirror_url(&text(&origin.bare));
        let first = origin.first.clone();
        upstream.set_commit(first.commit, first.root_tree);
        let snapfs = Arc::new(DirSnapfs::new(
            &node.config,
            &origin.work,
            Git::new(),
            &node.data.join("lower"),
        ));
        let owner = owner_peer(node.view);
        let base = first.commit.to_string();
        let long = Duration::from_secs(60);
        let holds = node.config.run_layout().holds();
        let hold_mounted =
            |id: WorktreeId| MountTable::snapshot().contains(&node.config.run_layout().hold(id));

        // An agent without its background threads answers a removal and
        // stops before the reap: the record is `removing`, the hold is
        // mounted, the upper is whole.
        let stack = Stack::start(&node, &snapfs, &upstream, false);
        let answered = stack.create(&base, owner);
        let kept = stack.create(&base, owner);
        node.write(&path_of(&kept.worktree).join("notes.txt"), "kept across the restart\n");
        let id = answered.worktree.id;
        // Pushed work: the ref the watch would have written.
        node.git
            .ok(&node.volume().common_dir(), &["update-ref", "refs/remotes/origin/main", &base]);
        assert!(matches!(stack.remove(id, false), Ok(Reply::Removed(_))));
        assert_eq!(stack.agent.reaps_queued(), 1);
        assert!(hold_mounted(id), "no hold under {}", holds.display());
        assert!(node.volume().upper(id).is_dir());
        // The agent goes without draining its queue, as a killed one.
        stack.agent.shut_down();
        hyperrepod::socket::wake(&stack.socket);
        stack.serving.join().unwrap().unwrap();
        drop(stack.agent);

        // The next start finishes it before it attaches anything; the
        // other worktree is found mounted, with its work.
        let stack = Stack::start(&node, &snapfs, &upstream, true);
        assert!(!node.volume().worktree(id).exists());
        assert!(!hold_mounted(id));
        let records = stack.agent.deps().lifecycle.list().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].state, WorktreeState::Live);
        let (out, _) = node.status(&path_of(&kept.worktree), &[]);
        assert!(out.ends_with("notes.txt\n") && out.lines().count() == 1, "{out}");

        // A forced removal of a worktree a process is inside: the mount
        // is detached lazily and the worktree condemned. Nothing of it
        // is deleted while the process lives; the reap worker deletes it
        // when the kernel says the upper is free.
        let busy = stack.create(&base, owner);
        let busy_path = path_of(&busy.worktree);
        let mut inside = Command::new("sleep")
            .arg("600")
            .current_dir(&busy_path)
            .owner(node.view.uid, node.view.gid)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let Ok(Reply::Removed(removed)) = stack.remove(busy.worktree.id, true) else {
            panic!("the forced removal was refused");
        };
        assert!(removed.condemned);
        let busy_upper = node.volume().upper(busy.worktree.id);
        std::thread::sleep(Duration::from_millis(2_500));
        assert!(busy_upper.is_dir(), "a condemned upper was deleted under its user");
        inside.kill().unwrap();
        inside.wait().unwrap();
        let waited = Instant::now();
        node.wait_gone(busy.worktree.id);
        println!(
            "RESULT condemned deleted_after_its_user_left_ms={:.0}",
            waited.elapsed().as_secs_f64() * 1e3
        );

        // The create above found no template and asked for the bake:
        // the background worker has ended it before the node is emptied.
        until("the bake a create asked for has ended", long, || {
            !stack.events_of(op::TEMPLATE_BAKE).is_empty()
        });

        // A guarded removal with work in it is refused and nothing is
        // queued; forced, the reap worker deletes it.
        let refused = stack.remove(kept.worktree.id, false).unwrap_err();
        assert_eq!(refused.code, "worktree.work_exists");
        assert_eq!(stack.agent.reaps_queued(), 0);
        assert!(matches!(stack.remove(kept.worktree.id, true), Ok(Reply::Removed(_))));
        node.wait_gone(kept.worktree.id);
        until("the queue is empty", long, || stack.agent.reaps_queued() == 0);
        let reaps = stack.events_of(op::WORKTREE_REAP);
        assert!(reaps.iter().all(|event| event.outcome == Outcome::Ok), "{reaps:?}");
        stack.stop();
        node.assert_no_mounts();
    }

    /// The monorepo commit: stage A and stage B with their timings, the
    /// pre-warm walk over the plain checkout, the bake, and
    /// INV-INDEX-EQUIV at 100,000 entries.
    #[test]
    fn the_monorepo_commit_is_made_creatable_prewarmed_and_baked() {
        if !(Path::new(MONO).is_dir() && Path::new(PLAIN).is_dir()) {
            println!("{}", skip_unless(false, "the VM's monorepo fixtures").unwrap());
            return;
        }
        let meta = std::fs::metadata(PLAIN).unwrap();
        let Some(node) = Node::new("mono", Some((meta.uid(), meta.gid()))) else { return };
        let user_git = Git::as_user(node.view.uid, node.view.gid);
        let repo = commit_of(&user_git, Path::new(MONO), "HEAD");
        // The node mirror borrows the fixture's objects and is a
        // repository of its own: nothing the agent runs in its mirror
        // writes into the shared fixture. No URL is configured or
        // reported, so nothing is fetched either.
        let mirror_dir = node.config.node_layout().mirror();
        node.root_git.ok(&node.data, &["init", "--quiet", "--bare", &text(&mirror_dir)]);
        std::fs::write(mirror_dir.join("objects/info/alternates"), format!("{MONO}/objects\n"))
            .unwrap();
        let upstream = server(&node);
        upstream.set_ref(MAIN, repo.commit, repo.root_tree);
        let snapfs = Arc::new(DirSnapfs::new(
            &node.config,
            Path::new(MONO),
            user_git,
            &node.data.join("lower"),
        ));
        snapfs.serve_existing(repo.commit, Path::new(PLAIN));
        let stack = Stack::start(&node, &snapfs, &upstream, false);
        let agent = &stack.agent;

        // Stage A for one ref event.
        let event = hr_fetch::upstream::RefEvent {
            cursor: 1,
            name: Some(MAIN.to_owned()),
            old_commit: None,
            new_commit: Some(repo.commit),
            root_tree: Some(repo.root_tree),
            ingested_unix_ms: 0,
            reset: false,
        };
        let load = load_average();
        let started = Instant::now();
        let warm = refs::make_creatable(agent, &event).unwrap().unwrap();
        let creatable = started.elapsed();
        assert_eq!(stack.pinned_main(), Some(repo.commit));
        assert_eq!(node.remote_main(), Some(repo.commit));
        let stage_a = stack.stage("creatable").pop().unwrap();
        println!(
            "RESULT monorepo stage_a creatable_ms={:.1} [{}] (the snapshot step imports 100,000 \
             entries into the tree store from git ls-tree: a stand-in) load={load}",
            creatable.as_secs_f64() * 1e3,
            steps_ms(&stage_a)
        );
        // Creatable now, without a template: the native index.
        let owner = owner_peer(node.view);
        let native = stack.create("main", owner);
        assert!(!native.template_hit);
        assert_eq!(native.net_requests, 0);

        // Stage B.
        let load = load_average();
        let started = Instant::now();
        refs::make_warm(agent, &warm).unwrap();
        let warmed = started.elapsed();
        let stage_b = stack.stage("warm").pop().unwrap();
        let walk = stack.events_of(op::PREWARM).pop().unwrap();
        let baked = stack.events_of(op::TEMPLATE_BAKE).pop().unwrap();
        println!(
            "RESULT monorepo stage_b warm_ms={:.1} [{}] prewarm: directories={} files={} bytes={} \
             probes={} threads={} bake[{}] load={load}",
            warmed.as_secs_f64() * 1e3,
            steps_ms(&stage_b),
            walk.fields["directories"],
            walk.fields["files"],
            walk.fields["bytes"],
            walk.fields["probes"],
            node.config.snapfs.threads,
            steps_ms(&baked)
        );
        // Every file of the commit, and the `.git` file of the plain
        // checkout that stands in for the snapshot.
        assert_eq!(walk.fields["files"], 90_892);
        // A second walk, with the caches the first one filled.
        let started = Instant::now();
        let again = prewarm::prewarm(
            &node
                .config
                .run_layout()
                .snapshot(&SnapshotId { view: node.view, commit: repo.commit }),
            &node.config.snapfs.prewarm_probe_names,
            node.config.snapfs.threads,
        )
        .unwrap();
        println!(
            "RESULT monorepo prewarm.again ms={:.1} files={} load={}",
            started.elapsed().as_secs_f64() * 1e3,
            again.files,
            load_average()
        );
        let template = stack.template(node.view, repo.commit).unwrap();
        assert!(template.has_untracked_cache());

        // A worktree from the template, and INV-INDEX-EQUIV.
        let load = load_average();
        let started = Instant::now();
        let made_from = stack.create("main", owner);
        let create = started.elapsed();
        assert!(made_from.template_hit);
        let diff = check_delivery(&node, &stack, &made_from.worktree, &repo.root_tree);
        println!(
            "RESULT monorepo index_equiv index_bytes={} bytes_differing_outside_stat_records=0 \
             stat_records={} records_differing={} by_field={:?} create_ms={:.1} load={load}",
            diff.bytes,
            diff.stat_records,
            diff.records_differing,
            STAT_FIELDS
                .iter()
                .zip(diff.fields)
                .filter(|(_, count)| *count != 0)
                .collect::<Vec<_>>(),
            create.as_secs_f64() * 1e3
        );
        // The monorepo has dozens of top-level directories.
        assert_upper_directories_only(&diff, 57);
        // The worktree that was made before the template is clean too.
        let (out, err) = node.status(&path_of(&native.worktree), &[]);
        assert_eq!((out.as_str(), err.as_str()), ("", ""));

        for record in agent.deps().lifecycle.list().unwrap() {
            stack.remove(record.id, true).unwrap();
        }
        agent.drain_reaps();
        assert!(agent.deps().lifecycle.list().unwrap().is_empty());
        assert_eq!(snapfs.pins_held(), 0);
        snapfs.set_down(true);
        stack.stop();
        node.assert_no_mounts();
    }
}
