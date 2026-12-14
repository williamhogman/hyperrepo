//! The agent and `hr` on real overlays: Linux, root.
//!
//! Run by `scripts/vm-test.sh --root` in the test VM. The agent is the
//! library's `Agent` over the kernel's mounts, stock git and the system
//! clock, serving its real socket; `hr` and `hr-fsmonitor` are the built
//! binaries, run as the worktree's owner. Two things stand in for
//! processes that are other packages' work: the lower of every overlay
//! is a plain directory at the path snapfs would serve a snapshot at,
//! and snapfs and the server are the fakes of this crate and of
//! `hr-fetch`. The last part of the monorepo test runs the `hyperrepod`
//! binary itself over the same volume.
//!
//! Data is under `/var/lib/hyperrepo/p7-agent-cli`, mount points under
//! `/tmp/hr-p7-agent-cli-*`. Every test prints `SKIPPED` and returns
//! where it cannot run.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(not(target_os = "linux"))]
#[test]
fn the_agent_suite_needs_linux() {
    println!("{}", hr_testkit::privilege::skip_unless(false, "Linux and root").unwrap());
}

#[cfg(target_os = "linux")]
mod support;

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsString;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use hr_api::Config;
    use hr_api::control::{AgentClient, Reply, Request, Step};
    use hr_api::event::{EventSink, JsonLinesSink, op, read_events};
    use hr_api::snapfs::{SnapfsReply, SnapfsRequest};
    use hr_common::clock::Clock;
    use hr_common::{Counter, Counters, SnapshotId, Tier, Token, View, VolumeLayout, WorktreeId};
    use hr_fetch::FakeUpstream;
    use hr_store::{BlobStore, TreeStore};
    use hr_testkit::mounts::MountTable;
    use hr_testkit::privilege::{Privileges, skip_unless};
    use hr_track::judge::{CLOCK_STEP_TOLERANCE_NS, EpochBinding};
    use hr_worktree::Lifecycle;
    use hr_worktree::gitdir;
    use hr_worktree::lifecycle::Deps;
    use hr_worktree::mount::linux::KernelMounter;
    use hr_worktree::template::TemplateKey;
    use hyperrepod::agent::{Agent, AgentDeps, TierState, lifecycle_events};
    use hyperrepod::clock::SystemClock;
    use hyperrepod::probe::{ProbeOutcome, SystemProbe, probe};
    use hyperrepod::snapfs::FakeSnapfs;

    use crate::support::{
        AsOwner, Git, Repo, carry_contract, commit_of, import_trees, machine_tier, small_repo, text,
    };

    /// Where this package keeps data in the VM.
    const DATA: &str = "/var/lib/hyperrepo/p7-agent-cli";

    /// The read-only fixtures of the VM.
    const MONO: &str = "/var/lib/hyperrepo/mono.git";
    const PLAIN: &str = "/var/lib/hyperrepo/plain";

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

    /// The value at a percentile of a list, which is sorted here.
    fn percentile(values: &mut [f64], percent: f64) -> f64 {
        values.sort_by(f64::total_cmp);
        if values.is_empty() {
            return f64::NAN;
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let index = ((values.len() - 1) as f64 * percent / 100.0).round() as usize;
        values[index]
    }

    #[allow(clippy::cast_precision_loss)]
    fn micros(ns: u64) -> f64 {
        ns as f64 / 1e3
    }

    /// Unmount everything below `mounts` and remove both directories.
    fn cleanup(mounts: &Path, data: &Path) {
        let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let mut points: Vec<PathBuf> = table
            .lines()
            .filter_map(|line| line.split(' ').nth(4))
            .map(PathBuf::from)
            .filter(|point| point.starts_with(mounts))
            .collect();
        points.sort();
        for point in points.iter().rev() {
            let plain = Command::new("umount").arg(point).output();
            if !plain.is_ok_and(|output| output.status.success()) {
                let _ = Command::new("umount").arg("-l").arg(point).output();
            }
        }
        let _ = std::fs::remove_dir_all(mounts);
        let _ = std::fs::remove_dir_all(data);
    }

    /// Which commit a rig serves.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Fixture {
        /// The hand-made repository with every kind of entry.
        Small,
        /// The monorepo of the VM, read-only.
        Monorepo,
    }

    /// One node on the VM: a volume, a node state directory, the stand-in
    /// snapshot and the built binaries.
    struct Rig {
        data: PathBuf,
        mounts: PathBuf,
        config: Config,
        config_file: PathBuf,
        view: View,
        repo: Repo,
        /// Stock git as the worktrees' owner.
        git: Arc<Git>,
        trees: Arc<TreeStore>,
        before: MountTable,
        /// The directory of the built `hr`, `hr-fsmonitor` and
        /// `hyperrepod`.
        bins: PathBuf,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            cleanup(&self.mounts, &self.data);
        }
    }

    impl Rig {
        /// A rig, or `None` after printing why not.
        fn new(name: &str, fixture: Fixture) -> Option<Rig> {
            let found = Privileges::detect();
            let fixtures = fixture == Fixture::Small
                || (Path::new(MONO).is_dir() && Path::new(PLAIN).is_dir());
            if let Some(why) = skip_unless(
                found.linux && found.root && fixtures,
                "Linux, root and the VM's fixtures",
            ) {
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
            let mounts = PathBuf::from(format!("/tmp/hr-p7-agent-cli-{unique}"));
            cleanup(&mounts, &data);
            let before = MountTable::snapshot();
            std::fs::create_dir_all(&data).unwrap();
            std::fs::create_dir_all(&mounts).unwrap();

            let mut config = Config::default();
            config.node.state_dir = data.join("node");
            config.node.run_dir = mounts.join("run");
            config.node.slot_root = mounts.join("wt");
            config.node.bin_dir = data.join("bin");
            config.volume.path = data.join("volume");
            std::fs::create_dir_all(&config.node.state_dir).unwrap();
            let mirror = config.node_layout().mirror();
            let root_git = Git::new();

            let (view, repo, lower) = match fixture {
                Fixture::Small => {
                    // The default owner of the configuration; in a user
                    // namespace of one identity, the one owner there is.
                    let (uid, gid) = hr_testkit::privilege::owner_here((1000, 1000));
                    let view = View { contract: 1, uid, gid };
                    let source = data.join("source");
                    let repo = small_repo(&root_git, &source);
                    root_git
                        .ok(&data, &["clone", "--quiet", "--bare", &text(&source), &text(&mirror)]);
                    (view, repo, data.join("lower"))
                }
                Fixture::Monorepo => {
                    // The fixture's files belong to the VM's user: that
                    // is the view. Both are reached through links and
                    // never written.
                    let meta = std::fs::metadata(PLAIN).unwrap();
                    let view = View { contract: 1, uid: meta.uid(), gid: meta.gid() };
                    let git = Git::as_user(view.uid, view.gid);
                    let repo = commit_of(&git, Path::new(MONO), "HEAD");
                    // The node mirror borrows the fixture's objects and
                    // is a repository of its own: whatever the agent
                    // runs in its mirror (a fetch, a repack) writes
                    // there, never into the shared fixture.
                    root_git.ok(&data, &["init", "--quiet", "--bare", &text(&mirror)]);
                    std::fs::write(
                        mirror.join("objects/info/alternates"),
                        format!("{MONO}/objects\n"),
                    )
                    .unwrap();
                    (view, repo, PathBuf::from(PLAIN))
                }
            };
            config.repo.owner_uid = view.uid;
            config.repo.owner_gid = view.gid;
            let git = Arc::new(Git::as_user(view.uid, view.gid));
            let started = Instant::now();
            let trees = match fixture {
                Fixture::Small => import_trees(&root_git, &repo, &config.node_layout().trees()),
                Fixture::Monorepo => import_trees(&git, &repo, &config.node_layout().trees()),
            };
            println!(
                "INFO {name}: trees imported in {:.1} s, load {}",
                started.elapsed().as_secs_f64(),
                load_average()
            );

            if fixture == Fixture::Small {
                // The snapshot: a plain checkout on ext4 with the
                // contract's values.
                std::fs::create_dir_all(&lower).unwrap();
                let prefix = format!("--prefix={}/", lower.display());
                let scratch_index = [("GIT_INDEX_FILE", OsString::from(data.join("lower.index")))];
                for args in [
                    &["read-tree", &repo.commit.to_string()][..],
                    &["checkout-index", "--all", &prefix],
                ] {
                    let output = root_git.output(&repo.dir, args, &scratch_index);
                    assert!(output.success(), "{output:?}");
                }
                carry_contract(&trees.snapshot(), &repo.root_tree, &lower, view);
            }
            // At the path snapfs would serve it.
            let served = config.run_layout().snapshot(&SnapshotId { view, commit: repo.commit });
            std::fs::create_dir_all(served.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&lower, &served).unwrap();

            // The hook where every `config.worktree` names it, and the
            // configuration where `hr` and the agent binary read it.
            std::fs::create_dir_all(&config.node.bin_dir).unwrap();
            std::fs::copy(bins.join("hr-fsmonitor"), config.node.bin_dir.join("hr-fsmonitor"))
                .unwrap();
            let config_file = data.join("config.toml");
            let toml = format!(
                "[node]\nstate_dir = \"{}\"\nrun_dir = \"{}\"\nslot_root = \"{}\"\nbin_dir = \"{}\"\n\
                 [volume]\npath = \"{}\"\n[repo]\nowner_uid = {}\nowner_gid = {}\n",
                config.node.state_dir.display(),
                config.node.run_dir.display(),
                config.node.slot_root.display(),
                config.node.bin_dir.display(),
                config.volume.path.display(),
                view.uid,
                view.gid,
            );
            std::fs::write(&config_file, toml).unwrap();
            assert_eq!(Config::load(Some(&config_file), &|_| None).unwrap(), config);

            Some(Rig {
                data,
                mounts,
                config,
                config_file,
                view,
                repo,
                git,
                trees: Arc::new(trees),
                before,
                bins,
            })
        }

        fn volume(&self) -> VolumeLayout {
            VolumeLayout::of_volume(&self.config.volume.path)
        }

        fn socket(&self) -> PathBuf {
            self.config.run_layout().agent_socket()
        }

        /// Run `hr` as the worktrees' owner.
        fn hr(&self, args: &[&str], cwd: &Path) -> Output {
            Command::new(self.bins.join("hr"))
                .arg("--config")
                .arg(&self.config_file)
                .args(args)
                .current_dir(cwd)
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
        fn hr_json(&self, args: &[&str], cwd: &Path) -> serde_json::Value {
            let mut all = vec!["--json"];
            all.extend_from_slice(args);
            let output = self.hr(&all, cwd);
            assert!(
                output.status.success(),
                "hr {args:?}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice(&output.stdout).unwrap()
        }

        /// One counter of the agent, through `hr stats`.
        fn counter(&self, counter: Counter) -> u64 {
            let stats = self.hr_json(&["stats"], Path::new("/"));
            stats["processes"][0]["counters"][counter.name()].as_u64().unwrap()
        }

        /// `git status` in a worktree as its owner, through the hook:
        /// stdout and stderr.
        fn status(&self, worktree: &Path) -> (String, String) {
            let output = self.git.output(
                worktree,
                &["status", "--porcelain=v2"],
                &[("GIT_OPTIONAL_LOCKS", OsString::from("1"))],
            );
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

        /// Make HEAD of the base reachable from a remote-tracking ref, as
        /// the ref watch does with stock git, so that the removal guard
        /// sees it pushed.
        fn mark_pushed(&self) {
            let common = self.volume().common_dir();
            let commit = self.repo.commit.to_string();
            self.git.ok(&common, &["update-ref", "refs/remotes/origin/main", &commit]);
        }

        /// Wait until a worktree's directory is gone: its reap ended.
        fn wait_gone(&self, id: WorktreeId) {
            let dir = self.volume().worktree(id);
            let deadline = Instant::now() + Duration::from_secs(60);
            while dir.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!dir.exists(), "worktree {id} was not reaped");
        }

        /// The test is over: nothing of it may be left mounted.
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

    /// The agent of a rig, in this process, with its seams.
    struct Stack {
        agent: Arc<Agent>,
        serving: JoinHandle<Result<(), hyperrepod::AgentError>>,
        snapfs: Arc<FakeSnapfs>,
        upstream: Arc<FakeUpstream>,
        log: Arc<JsonLinesSink>,
        socket: PathBuf,
    }

    impl Stack {
        /// Start: recover, bind, serve.
        fn start(rig: &Rig) -> Stack {
            let config = rig.config.clone();
            let node = config.node_layout();
            let log = Arc::new(JsonLinesSink::open(&node.events("hyperrepod")).unwrap());
            let events: Arc<dyn EventSink> = log.clone();
            let clock = Arc::new(SystemClock::new().unwrap());
            let counters = Arc::new(Counters::new());
            let mounter = Arc::new(KernelMounter);
            // snapfs: up, with the session flags the probe asks for.
            let snapfs = Arc::new(FakeSnapfs::new());
            snapfs.serving(SnapfsReply::Hello {
                api_version: 1,
                session: 1,
                store_format: hr_store::FORMAT_VERSION,
                fuse_minor: 44,
                fuse_flags: SESSION_FLAGS,
            });
            snapfs.reporting(SnapfsReply::Stats {
                processes: Vec::new(),
                gauges: std::collections::BTreeMap::new(),
            });
            let server = rig.data.join("server");
            let upstream = Arc::new(FakeUpstream::new(
                Arc::new(TreeStore::open(&server.join("trees")).unwrap()),
                Arc::new(BlobStore::open(&server.join("blobs")).unwrap()),
            ));
            let lifecycle = Lifecycle::new(Deps {
                config: config.clone(),
                mounter: mounter.clone(),
                git: Arc::new(hr_worktree::git::SystemGit::new(&config.repo.git)),
                trees: rig.trees.clone(),
                clock: clock.clone(),
                counters: Arc::clone(&counters),
                events: lifecycle_events(Arc::clone(&events)),
            });
            let probe = Arc::new(SystemProbe::new(&config, mounter, snapfs.clone()));
            let agent = Arc::new(Agent::new(AgentDeps {
                config,
                lifecycle,
                upstream: upstream.clone(),
                snapfs: snapfs.clone(),
                probe,
                clock,
                counters,
                events,
            }));
            agent.set_event_log(Arc::clone(&log));
            agent.recover().unwrap();
            let listener = hyperrepod::socket::bind(&agent).unwrap();
            let serving = {
                let agent = Arc::clone(&agent);
                std::thread::spawn(move || hyperrepod::socket::serve(&agent, &listener))
            };
            Stack { agent, serving, snapfs, upstream, log, socket: rig.socket() }
        }

        /// Stop serving, finish the removals that were answered and
        /// write the event log out. Worktrees stay mounted.
        fn stop(self) {
            self.agent.shut_down();
            hyperrepod::socket::wake(&self.socket);
            self.serving.join().unwrap().unwrap();
            self.agent.drain_reaps();
            self.log.close();
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    /// Every hook query the agent failed so far, as its events say: for
    /// the message of an assertion. The log's writer runs behind the
    /// agent, so a moment is given to it.
    fn hook_failures(rig: &Rig) -> Vec<String> {
        std::thread::sleep(Duration::from_millis(200));
        let text = std::fs::read_to_string(rig.config.node_layout().events("hyperrepod"))
            .unwrap_or_default();
        read_events(&text)
            .unwrap_or_default()
            .into_iter()
            .filter(|event| event.op == op::HOOK_ANSWER)
            .filter_map(|event| event.error)
            .map(|error| format!("{}: {}", error.code, error.message))
            .collect()
    }

    /// Every hook answer that was `/` so far, with the reason its event
    /// gives: for the message of an assertion.
    fn slash_answers(rig: &Rig) -> Vec<String> {
        std::thread::sleep(Duration::from_millis(200));
        let text = std::fs::read_to_string(rig.config.node_layout().events("hyperrepod"))
            .unwrap_or_default();
        read_events(&text)
            .unwrap_or_default()
            .into_iter()
            .filter(|event| event.op == op::HOOK_ANSWER)
            .filter(|event| {
                event.fields.get("answer").and_then(serde_json::Value::as_str) == Some("slash")
            })
            .map(|event| format!("{:?}", event.fields))
            .collect()
    }

    /// The events of the agent's log, after its writer has been closed.
    fn events_of(rig: &Rig) -> Vec<hr_api::Event> {
        let text = std::fs::read_to_string(rig.config.node_layout().events("hyperrepod")).unwrap();
        read_events(&text).unwrap()
    }

    /// A worktree as `hr --json create` printed it: id and path.
    fn made(reply: &serde_json::Value) -> (WorktreeId, PathBuf) {
        let worktree = &reply["worktree"];
        (
            worktree["id"].as_str().unwrap().parse().unwrap(),
            PathBuf::from(worktree["path"].as_str().unwrap()),
        )
    }

    fn step_names(reply: &serde_json::Value) -> Vec<String> {
        reply["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["name"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn the_system_clock_ends_no_epoch_in_ten_thousand_checks() {
        let found = Privileges::detect();
        if let Some(why) = skip_unless(found.linux, "Linux") {
            println!("{why}");
            return;
        }
        let clock = SystemClock::new().unwrap();
        let rounds = knob("HR_P7_CLOCK_CHECKS", 10_000);
        let binding = EpochBinding::now(&clock, 7).unwrap();
        let mut ended = 0u32;
        let mut moved = 0u32;
        let (mut offsets, mut uncertainties) = (Vec::new(), Vec::new());
        for _ in 0..rounds {
            match binding.check(&clock, 7) {
                Ok(kept) if kept == binding => {}
                Ok(_) => moved += 1,
                Err(_) => ended += 1,
            }
            let reading = clock.offset();
            #[allow(clippy::cast_precision_loss)]
            offsets.push((reading.offset_ns - binding.clock_offset_ns) as f64);
            #[allow(clippy::cast_precision_loss)]
            uncertainties.push(reading.uncertainty_ns as f64);
        }
        let (low, high) = (percentile(&mut offsets, 0.0), percentile(&mut offsets, 100.0));
        println!(
            "RESULT clock.offset n={rounds} spread_ns={:.0} min_ns={low:.0} p50_ns={:.0} p99_ns={:.0} \
             max_ns={high:.0} uncertainty_ns p50={:.0} p99={:.0} max={:.0} tolerance_ns={} \
             epochs_ended={ended} bindings_moved={moved} load={}",
            high - low,
            percentile(&mut offsets, 50.0),
            percentile(&mut offsets, 99.0),
            percentile(&mut uncertainties, 50.0),
            percentile(&mut uncertainties, 99.0),
            percentile(&mut uncertainties, 100.0),
            CLOCK_STEP_TOLERANCE_NS,
            load_average()
        );
        assert_eq!(ended, 0, "an epoch ended with no clock step");
        assert_eq!(moved, 0, "a binding moved with no clock step");
    }

    /// In a user namespace the kernel refuses the privileged options, a
    /// refusal and not a failure to try: the probe goes on to the
    /// rootless tier, whose every step passes on a real overlay with
    /// `userxattr`. A volume whose records were made in the privileged
    /// tier is a floor this node is below: nothing is created.
    #[test]
    fn the_system_probe_finds_the_rootless_tier_in_a_user_namespace_and_leaves_nothing() {
        if let Some(why) = hr_testkit::privilege::skip_unless_one_identity(
            "a kernel that refuses the privileged overlay options",
        ) {
            println!("{why}");
            return;
        }
        let Some(rig) = Rig::new("probe-rootless", Fixture::Small) else { return };
        let snapfs = Arc::new(FakeSnapfs::new());
        let system = SystemProbe::new(&rig.config, Arc::new(KernelMounter), snapfs.clone());
        std::fs::create_dir_all(&rig.config.volume.path).unwrap();
        // snapfs is down: nothing is concluded, and no tier is lowered.
        assert_eq!(probe(&system, None).outcome, ProbeOutcome::Unavailable);
        snapfs.serving(SnapfsReply::Hello {
            api_version: 1,
            session: 1,
            store_format: hr_store::FORMAT_VERSION,
            fuse_minor: 44,
            fuse_flags: SESSION_FLAGS,
        });
        let report = probe(&system, Some(Tier::Rootless));
        for finding in &report.findings {
            println!("INFO probe {:?} {} {}", finding.severity, finding.check, finding.message);
        }
        assert_eq!(report.outcome, ProbeOutcome::Ready(Tier::Rootless), "{report:?}");
        // The kernel, the privileged session, the privileged overlay
        // that was refused, then the four rootless steps.
        let said: Vec<(&str, hr_api::control::Severity)> = report
            .findings
            .iter()
            .map(|finding| (finding.check.as_str(), finding.severity))
            .collect();
        assert_eq!(
            said,
            [
                (hyperrepod::probe::check::KERNEL, hr_api::control::Severity::Ok),
                (hyperrepod::probe::check::SESSION, hr_api::control::Severity::Ok),
                (hyperrepod::probe::check::OVERLAY, hr_api::control::Severity::Warning),
                (hyperrepod::probe::check::SESSION, hr_api::control::Severity::Ok),
                (hyperrepod::probe::check::OVERLAY, hr_api::control::Severity::Ok),
                (hyperrepod::probe::check::COPY_UP, hr_api::control::Severity::Ok),
                (hyperrepod::probe::check::XATTRS, hr_api::control::Severity::Ok),
            ],
            "{report:?}"
        );
        // Records of the privileged tier on the volume: this node is
        // below them, which is an error and never a fallback.
        let below = probe(&system, Some(Tier::Privileged));
        assert_eq!(below.outcome, ProbeOutcome::Unsupported, "{below:?}");
        assert_eq!(below.findings.last().unwrap().check, hyperrepod::probe::check::FLOOR);
        // The scratch overlay and its layers are gone.
        assert!(!rig.config.volume.path.join("probe").exists());
        rig.assert_no_mounts();
    }

    #[test]
    fn the_system_probe_finds_the_privileged_tier_and_leaves_nothing() {
        if let Some(why) = hr_testkit::privilege::skip_in_one_identity("the privileged tier") {
            println!("{why}");
            return;
        }
        let Some(rig) = Rig::new("probe", Fixture::Small) else { return };
        let snapfs = Arc::new(FakeSnapfs::new());
        let system = SystemProbe::new(&rig.config, Arc::new(KernelMounter), snapfs.clone());
        std::fs::create_dir_all(&rig.config.volume.path).unwrap();

        // snapfs is down: nothing is concluded.
        let report = probe(&system, None);
        assert_eq!(report.outcome, ProbeOutcome::Unavailable, "{report:?}");
        // It answers, with the session this release needs: every step of
        // the privileged tier is tried on a real overlay and passes.
        snapfs.serving(SnapfsReply::Hello {
            api_version: 1,
            session: 1,
            store_format: hr_store::FORMAT_VERSION,
            fuse_minor: 44,
            fuse_flags: SESSION_FLAGS,
        });
        let started = Instant::now();
        let report = probe(&system, Some(Tier::Privileged));
        println!(
            "RESULT probe outcome={:?} kernel={} took_ms={:.1}",
            report.outcome,
            report.kernel,
            started.elapsed().as_secs_f64() * 1e3
        );
        for finding in &report.findings {
            println!("INFO probe {:?} {} {}", finding.severity, finding.check, finding.message);
        }
        assert_eq!(report.outcome, ProbeOutcome::Ready(Tier::Privileged), "{report:?}");
        assert_eq!(report.findings.len(), 6);
        // A session without the resend notification is refused for both
        // tiers: the node makes no worktree.
        snapfs.serving(SnapfsReply::Hello {
            api_version: 1,
            session: 1,
            store_format: hr_store::FORMAT_VERSION,
            fuse_minor: 30,
            fuse_flags: 1 << 17,
        });
        assert_eq!(probe(&system, None).outcome, ProbeOutcome::Unsupported);
        // The scratch overlay and its layers are gone.
        assert!(!rig.config.volume.path.join("probe").exists());
        rig.assert_no_mounts();
    }

    /// Step 3 of the start (section 10.2): the agent opens the tree
    /// store snapfs made. On a node where snapfs never ran it leaves at
    /// once, with the path, and binds no socket (R-ENG-FAIL-CLOSED).
    /// The order of the processes is the service manager's, not a wait
    /// inside the agent.
    #[test]
    fn the_binary_on_a_node_with_no_tree_store_leaves_at_once_and_names_it() {
        let dir = PathBuf::from(format!("/tmp/hr-p7-agent-cli-nostore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config_file = dir.join("config.toml");
        let toml = format!(
            "[node]\nstate_dir = \"{0}/node\"\nrun_dir = \"{0}/run\"\nslot_root = \"{0}/wt\"\n\
             bin_dir = \"{0}/bin\"\n[volume]\npath = \"{0}/volume\"\n",
            dir.display()
        );
        std::fs::write(&config_file, toml).unwrap();
        let config = Config::load(Some(&config_file), &|_| None).unwrap();
        let store = config.node_layout().trees();
        assert!(!store.exists());

        let started = Instant::now();
        let agent = Command::new(env!("CARGO_BIN_EXE_hyperrepod"))
            .arg("--config")
            .arg(&config_file)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let took = started.elapsed();
        let said = String::from_utf8_lossy(&agent.stderr);
        println!(
            "RESULT agent.start.no_tree_store exit={:?} took_ms={:.0} load={}",
            agent.status.code(),
            took.as_secs_f64() * 1e3,
            load_average()
        );
        assert_eq!(agent.status.code(), Some(1), "{said}");
        assert!(said.contains(&format!("open the tree store at {}", store.display())), "{said}");
        assert!(!config.run_layout().agent_socket().exists(), "the agent bound its socket");
        // At once: there is no wait for a store inside the agent. The
        // bound is wide for a loaded machine; a wait of any use to a
        // late snapfs would be many times longer.
        assert!(took < Duration::from_secs(10), "the agent took {took:?} to leave");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// In the rootless tier the socket reaches callers the mounts do
    /// not reach. A caller whose mount namespace shows something else
    /// at the snapfs mount point is handed no worktree: `hr create` and
    /// `hr fork` exit with the refusal, print no path and make nothing.
    /// The caller here is a real process in a private copy of the mount
    /// table; one outside the user namespace cannot be made from inside
    /// it (external-caller rootless tests verify that case). A second caller
    /// has a private copy that does show the snapfs mount point and
    /// never gets a worktree's overlay: it is refused after the mount,
    /// and the creation is taken back.
    #[test]
    fn a_caller_that_does_not_see_the_mounts_is_handed_no_worktree_in_the_rootless_tier() {
        if let Some(why) = hr_testkit::privilege::skip_unless_one_identity(
            "an agent in the rootless tier, whose mounts reach no caller outside its namespace",
        ) {
            println!("{why}");
            return;
        }
        let Some(rig) = Rig::new("sight", Fixture::Small) else { return };
        let stack = Stack::start(&rig);
        assert_eq!(stack.agent.tier(), TierState::Ready(Tier::Rootless));
        stack.upstream.set_ref("refs/heads/main", rig.repo.commit, rig.repo.root_tree);
        let snapshot = || {
            stack.snapfs.then(SnapfsReply::Snapshot {
                root_tree: rig.repo.root_tree,
                net_requests: 0,
                trees_fetched: 0,
                pin: 1,
            });
            stack.snapfs.then(SnapfsReply::Done);
        };
        // `hr`, run in a mount namespace of its own in which the snapfs
        // mount point is another file system.
        let blind_hr = |args: &[&str]| {
            let script = "mount -t tmpfs none \"$0\" && exec \"$@\"";
            Command::new("unshare")
                .args(["--mount", "--propagation", "private", "sh", "-c", script])
                .arg(rig.config.run_layout().snap_mount())
                .arg(rig.bins.join("hr"))
                .arg("--config")
                .arg(&rig.config_file)
                .args(args)
                .current_dir("/")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .output()
                .unwrap()
        };
        let refused = |output: &Output, what: &str| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{what}: {output:?}");
            assert!(output.stdout.is_empty(), "{what} printed {:?}", output.stdout);
            assert!(stderr.contains("agent.caller_outside"), "{what}: {stderr}");
            assert!(stderr.contains("unsupported"), "{what}: {stderr}");
        };

        let asked_before = stack.snapfs.requests().len();
        refused(&blind_hr(&["create", "--base", "main", "out"]), "hr create");
        assert_eq!(stack.snapfs.requests().len(), asked_before, "snapfs was asked");
        assert!(stack.agent.deps().lifecycle.list().unwrap().is_empty());
        assert!(std::fs::read_dir(rig.volume().worktrees()).unwrap().next().is_none());
        assert!(
            std::fs::read_dir(&rig.config.node.slot_root)
                .map_or(true, |mut dir| dir.next().is_none())
        );

        // The same caller where the mounts are: served as ever.
        snapshot();
        let created = rig.hr_json(&["create", "--base", "main", "in"], Path::new("/"));
        let (id, path) = made(&created);
        assert!(path.join("README.md").is_file());

        // A fork is the same question, and the source is not touched.
        refused(&blind_hr(&["fork", "in", "fork-out"]), "hr fork");
        assert_eq!(stack.agent.deps().lifecycle.list().unwrap().len(), 1);

        // A tool inside the namespace that made itself a private copy
        // of the mount table (`unshare --mount`, whose default
        // propagation is private) has the snapfs mount point as the
        // agent has it, and passes that question. It never gets the
        // overlay of a worktree made afterwards: the path would be the
        // bare slot directory for it. The agent asks about the new
        // worktree's own slot once it is mounted and takes the creation
        // or the fork back: no path, nothing made, the source as it was.
        let copy_hr = |args: &[&str]| {
            Command::new("unshare")
                .arg("--mount")
                .arg(rig.bins.join("hr"))
                .arg("--config")
                .arg(&rig.config_file)
                .args(args)
                .current_dir("/")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .output()
                .unwrap()
        };
        let unseen = |output: &Output, what: &str| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{what}: {output:?}");
            assert!(output.stdout.is_empty(), "{what} printed {:?}", output.stdout);
            assert!(stderr.contains("worktree.unseen"), "{what}: {stderr}");
            assert!(stderr.contains("unsupported"), "{what}: {stderr}");
        };
        let slots = || {
            let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
            let root = format!(" {}/", rig.config.node.slot_root.display());
            table.lines().filter(|line| line.contains(&root)).count()
        };
        assert_eq!(slots(), 1);
        unseen(&copy_hr(&["create", "--base", "main", "copy"]), "hr create from a private copy");
        unseen(&copy_hr(&["fork", "in", "fork-copy"]), "hr fork from a private copy");
        assert_eq!(slots(), 1, "an overlay of a refused worktree is still mounted");
        let records = stack.agent.deps().lifecycle.list().unwrap();
        assert_eq!(records.iter().map(|record| record.id).collect::<Vec<_>>(), [id]);
        assert_eq!(std::fs::read_dir(rig.volume().worktrees()).unwrap().count(), 1);
        assert!(path.join("README.md").is_file());
        // The requests that hand out nothing answer it.
        assert!(copy_hr(&["list"]).status.success());
        println!(
            "RESULT agent.caller_sight outside=agent.caller_outside \
             private_copy_inside=worktree.unseen left=nothing"
        );
        // What hands out no worktree still answers that caller.
        let listed = blind_hr(&["list"]);
        assert!(listed.status.success(), "{listed:?}");
        assert!(String::from_utf8_lossy(&listed.stdout).contains("in"), "{listed:?}");

        let removed = rig.hr(&["remove", "--force", "in"], Path::new("/"));
        assert!(removed.status.success(), "{removed:?}");
        rig.wait_gone(id);
        stack.stop();
        rig.assert_no_mounts();
    }

    /// The rootless tier has one owner, the agent's own. A caller the
    /// kernel names with any other identity (a user outside the
    /// namespace reads as the overflow id) is refused before snapfs or
    /// the server is asked for a view nobody could own, and nothing is
    /// made. The one owner creates as ever.
    #[test]
    fn a_caller_of_another_identity_is_refused_in_a_namespace_of_one_identity() {
        if let Some(why) = hr_testkit::privilege::skip_unless_one_identity(
            "an agent whose worktrees have one owner",
        ) {
            println!("{why}");
            return;
        }
        let Some(rig) = Rig::new("owner", Fixture::Small) else { return };
        let stack = Stack::start(&rig);
        assert_eq!(stack.agent.tier(), TierState::Ready(Tier::Rootless));
        stack.upstream.set_ref("refs/heads/main", rig.repo.commit, rig.repo.root_tree);
        let create = Request::Create(hr_api::control::CreateRequest {
            base: "main".to_owned(),
            branch: None,
            name: Some("theirs".to_owned()),
            link: None,
        });
        let asked_before = stack.snapfs.requests().len();
        for (uid, gid) in [(65534, 65534), (1000, 1000), (rig.view.uid, 1001)] {
            let peer = hyperrepod::agent::Peer { uid, gid, pid: 7 };
            let refused = stack.agent.handle(&create, peer).unwrap_err();
            assert_eq!(
                (refused.kind, refused.code.as_str()),
                (hr_common::ErrorKind::Unsupported, "worktree.owner_unmapped"),
                "{uid}:{gid}: {refused:?}"
            );
            assert!(refused.message.contains(&format!("{uid}:{gid}")), "{refused:?}");
        }
        assert_eq!(stack.snapfs.requests().len(), asked_before, "snapfs was asked for a view");
        assert!(stack.agent.deps().lifecycle.list().unwrap().is_empty());
        assert!(std::fs::read_dir(rig.volume().worktrees()).unwrap().next().is_none());
        // The one owner, through `hr` and the socket.
        stack.snapfs.then(SnapfsReply::Snapshot {
            root_tree: rig.repo.root_tree,
            net_requests: 0,
            trees_fetched: 0,
            pin: 1,
        });
        stack.snapfs.then(SnapfsReply::Done);
        let created = rig.hr_json(&["create", "--base", "main", "ours"], Path::new("/"));
        assert_eq!(created["worktree"]["view"], rig.view.to_string());
        let (ours, _) = made(&created);
        let removed = rig.hr(&["remove", "--force", "ours"], Path::new("/"));
        assert!(removed.status.success(), "{removed:?}");
        rig.wait_gone(ours);
        stack.stop();
        rig.assert_no_mounts();
    }

    #[test]
    fn create_status_edit_commit_and_remove_on_a_small_repository() {
        let Some(rig) = Rig::new("small", Fixture::Small) else { return };
        let stack = Stack::start(&rig);
        assert_eq!(stack.agent.tier(), TierState::Ready(machine_tier()));
        let root = Path::new("/");
        let hello = rig.hr_json(&["hello"], root);
        assert_eq!(
            (hello["tier"].as_str(), hello["snapfs_up"].as_bool()),
            (Some(machine_tier().to_string().as_str()), Some(true))
        );

        // A create at a commit the node has never used: one resolve, one
        // snapshot with its pin, the pin released.
        stack.upstream.set_ref("refs/heads/main", rig.repo.commit, rig.repo.root_tree);
        stack.snapfs.then(SnapfsReply::Snapshot {
            root_tree: rig.repo.root_tree,
            net_requests: 0,
            trees_fetched: 0,
            pin: 1,
        });
        stack.snapfs.then(SnapfsReply::Done);
        let created = rig.hr_json(&["create", "--base", "main", "one"], root);
        let (one, one_path) = made(&created);
        assert_eq!(created["net_requests"], 1);
        assert_eq!(created["worktree"]["view"], rig.view.to_string());
        assert_eq!(
            step_names(&created),
            ["snapshot", "request", "upper", "gitdir", "mount", "index", "reply"]
        );
        let pinned = |stack: &Stack| {
            stack
                .snapfs
                .requests()
                .iter()
                .filter(|request| {
                    matches!(
                        request,
                        SnapfsRequest::EnsureSnapshot(_) | SnapfsRequest::Unpin { .. }
                    )
                })
                .count()
        };
        assert_eq!(pinned(&stack), 2);

        // The first status: clean, through the real hook, with an empty
        // answer.
        let (out, err) = rig.status(&one_path);
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        assert_eq!(rig.counter(Counter::HookAnswersEmpty), 1);
        assert_eq!(rig.counter(Counter::HookAnswersSlash), 0);
        assert_eq!(rig.counter(Counter::HookErrors), 0);
        // `hr status` agrees and vouches for it.
        let status = rig.hr(&["status"], &one_path.join("src"));
        assert!(status.status.success() && status.stdout.is_empty(), "{status:?}");
        let status = rig.hr_json(&["status", "one"], root);
        assert_eq!(status["status"]["clean"], true);
        assert_eq!(status["status"]["health"]["session_current"], true);

        // Edits: a changed file, a new file, and a build directory git
        // ignores as a whole.
        rig.write(&one_path.join("README.md"), "# fixture\nedited\n");
        rig.write(&one_path.join("src/new.rs"), "pub fn new() {}\n");
        rig.write(&one_path.join("src/target/debug/out.o"), "object");
        let (out, err) = rig.status(&one_path);
        assert_eq!(err, "");
        let mut changed: Vec<&str> =
            out.lines().map(|line| line.rsplit(' ').next().unwrap()).collect();
        changed.sort_unstable();
        assert_eq!(changed, ["README.md", "src/new.rs"], "{out}");
        // Stock git was asked once about the new root, by name.
        assert_eq!(rig.counter(Counter::HookIgnoreChecks), 1);
        assert_eq!(rig.counter(Counter::HookErrors), 0, "{:?}", hook_failures(&rig));
        let dirty = rig.hr(&["status"], &one_path);
        assert_eq!(dirty.status.code(), Some(1));
        assert_eq!(String::from_utf8_lossy(&dirty.stdout).lines().count(), 2);

        // Add and commit with stock git; the tree is clean again.
        rig.git.ok(&one_path, &["add", "--all"]);
        rig.git.ok(&one_path, &["commit", "--quiet", "--message", "work"]);
        let (out, err) = rig.status(&one_path);
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        let head = rig.git.text(&one_path, &["rev-parse", "HEAD"]);
        assert_ne!(head, rig.repo.commit.to_string());
        assert_eq!(rig.git.text(&one_path, &["rev-parse", "HEAD^"]), rig.repo.commit.to_string());
        assert_eq!(rig.git.text(&one_path, &["status", "--porcelain"]), "");

        // A guarded removal refuses work that was never pushed.
        let refused = rig.hr(&["remove", "one"], root);
        assert_eq!(refused.status.code(), Some(3), "{refused:?}");
        assert!(
            String::from_utf8_lossy(&refused.stderr)
                .starts_with("hr: worktree.work_exists (refused)")
        );
        assert!(one_path.join("src/new.rs").exists());

        // A second create at the same ref: this node has not pinned it,
        // so the server says where it points (one request), and that
        // commit is live: no snapshot call, no pin.
        let second = rig.hr_json(&["create", "--base", "main", "two"], root);
        let (two, two_path) = made(&second);
        assert_eq!(second["net_requests"], 1);
        assert_eq!(pinned(&stack), 2);
        assert_eq!(stack.upstream.request_count(), 2);
        // By the commit itself it is the short way: memory only. And
        // `hr create` prints the path and nothing else.
        let third = rig.hr(&["create", "--base", &rig.repo.commit.to_string(), "three"], root);
        assert!(third.status.success(), "{third:?}");
        assert_eq!(stack.upstream.request_count(), 2);
        let three_path = PathBuf::from(String::from_utf8(third.stdout).unwrap().trim_end());
        assert!(three_path.join("README.md").is_file());

        // A fork carries the uncommitted state of its source.
        rig.write(&two_path.join("docs/guide.md"), "changed in two\n");
        let fork = rig.hr_json(&["fork", "two", "fork-of-two"], root);
        let (fork_id, fork_path) = made(&fork);
        let (out, err) = rig.status(&fork_path);
        assert_eq!(err, "");
        assert!(out.ends_with("docs/guide.md\n") && out.lines().count() == 1, "{out}");
        assert_eq!(
            std::fs::read_to_string(fork_path.join("docs/guide.md")).unwrap(),
            "changed in two\n"
        );

        // The list: the caller's worktrees, by name.
        let listed = rig.hr(&["list"], root);
        let listed = String::from_utf8(listed.stdout).unwrap();
        assert_eq!(listed.lines().count(), 5, "{listed}");
        for name in ["one", "two", "three", "fork-of-two"] {
            assert!(listed.lines().any(|line| line.starts_with(name)), "{listed}");
        }

        // As the oracle's provider asks for it: on a new branch, at a
        // path the caller chose, which is a symlink to the slot.
        let links = rig.data.join("links");
        std::fs::create_dir_all(&links).unwrap();
        std::os::unix::fs::chown(&links, Some(rig.view.uid), Some(rig.view.gid)).unwrap();
        let link = links.join("wt");
        let linked = rig.hr(
            &["create", "--base", &rig.repo.commit.to_string(), "--branch", "topic", "--link"],
            &links,
        );
        // `--link` needs its value: a usage error, exit 2, nothing made.
        assert_eq!(linked.status.code(), Some(2), "{linked:?}");
        let linked = rig.hr(
            &[
                "create",
                "--base",
                &rig.repo.commit.to_string(),
                "--branch",
                "topic",
                "--link",
                "wt",
                "linked",
            ],
            &links,
        );
        assert!(linked.status.success(), "{linked:?}");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(rig.git.text(&link, &["symbolic-ref", "--short", "HEAD"]), "topic");
        let (out, err) = rig.status(&link);
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        rig.write(&link.join("docs/guide.md"), "kept across a remount\n");
        // A worktree argument without a slash is a name; with one, a
        // path, read against the caller's directory.
        let status = rig.hr(&["status", "wt"], &links);
        assert_eq!(status.status.code(), Some(4), "{status:?}");
        let status = rig.hr(&["status", "./wt"], &links);
        assert_eq!(status.status.code(), Some(1), "{status:?}");

        // Detach and attach, as the oracle's `remount` event: root's to
        // ask, and nobody else's. Every worktree comes back with its
        // work, and git still sees it.
        // In a user namespace of one identity the owner is the root of
        // the namespace: there is no other user to refuse.
        match hr_testkit::privilege::skip_in_one_identity(
            "a user who is not root, to be refused a root-only request",
        ) {
            Some(why) => println!("{why}"),
            None => {
                let refused = rig.hr(&["detach"], root);
                assert_eq!(refused.status.code(), Some(3), "{refused:?}");
            }
        }
        let detached = rig.hr_as_root(&["detach"]);
        assert!(detached.status.success(), "{detached:?}");
        assert!(!link.join("README.md").exists());
        let attached = rig.hr_as_root(&["--json", "attach"]);
        assert!(attached.status.success(), "{attached:?}");
        let attached: serde_json::Value = serde_json::from_slice(&attached.stdout).unwrap();
        assert_eq!(attached["attached"].as_array().unwrap().len(), 5, "{attached}");
        let (out, err) = rig.status(&link);
        assert_eq!(err, "");
        assert!(out.ends_with("docs/guide.md\n") && out.lines().count() == 1, "{out}");
        assert_eq!(rig.counter(Counter::HookErrors), 0, "{:?}", hook_failures(&rig));
        // Removed by the path the caller knows it by; the symlink goes
        // with it.
        let removed = rig.hr(&["remove", "--force", &link.display().to_string()], root);
        assert!(removed.status.success(), "{removed:?}");
        assert!(std::fs::symlink_metadata(&link).is_err());

        // A clean, pushed worktree is removed by the guard's leave, and
        // the thread that answered finishes the removal.
        rig.mark_pushed();
        let removed = rig.hr(&["remove", &three_path.display().to_string()], root);
        assert!(removed.status.success(), "{removed:?}");
        assert!(String::from_utf8_lossy(&removed.stdout).starts_with("removed "));
        assert!(!three_path.join("README.md").exists());
        // Work is removed only with force.
        for (name, id) in [("one", one), ("two", two), ("fork-of-two", fork_id)] {
            let removed = rig.hr_json(&["remove", "--force", name], root);
            assert_eq!(removed["condemned"], false);
            rig.wait_gone(id);
        }
        let listed = rig.hr_json(&["list"], root);
        assert_eq!(listed["worktrees"].as_array().unwrap().len(), 0);

        // Doctor: the probe, the agent and the volume, one line each.
        let doctor = rig.hr_json_any(&["doctor"], root);
        let findings = doctor["findings"].as_array().unwrap();
        for finding in findings {
            println!(
                "INFO doctor {} {} {}",
                finding["severity"].as_str().unwrap(),
                finding["check"].as_str().unwrap(),
                finding["message"].as_str().unwrap()
            );
        }
        let severity = |check: &str| {
            findings
                .iter()
                .find(|finding| finding["check"] == check)
                .map(|finding| finding["severity"].as_str().unwrap().to_owned())
        };
        assert_eq!(severity("doctor.agent.snapfs").as_deref(), Some("ok"));
        assert_eq!(severity("doctor.agent.attributes").as_deref(), Some("ok"));
        assert_eq!(severity("doctor.probe.xattrs").as_deref(), Some("ok"));

        stack.stop();
        // One event per operation, with the agent's step in front of a
        // creation's.
        let events = events_of(&rig);
        let creates: Vec<_> =
            events.iter().filter(|event| event.op == op::WORKTREE_CREATE).collect();
        assert_eq!(creates.len(), 4);
        assert_eq!(creates[0].steps[0].name, "snapshot");
        assert_eq!(creates[2].steps[0].name, "request");
        assert!(events.iter().any(|event| event.op == op::HOOK_ANSWER));
        assert!(events.iter().any(|event| event.op == op::WORKTREE_REAP));
        // The branch form has its own step, between the agent's and the
        // upper.
        assert_eq!(creates[3].steps[1].name, "branch");
        rig.assert_no_mounts();
    }

    impl Rig {
        /// Run `hr --json` where exit 1 is an answer too.
        fn hr_json_any(&self, args: &[&str], cwd: &Path) -> serde_json::Value {
            let mut all = vec!["--json"];
            all.extend_from_slice(args);
            let output = self.hr(&all, cwd);
            assert!(matches!(output.status.code(), Some(0 | 1)), "{output:?}");
            serde_json::from_slice(&output.stdout).unwrap()
        }
    }

    /// The median, in microseconds, of one step over many creations.
    fn median_us(runs: &[Vec<Step>], name: &str) -> f64 {
        let mut values: Vec<f64> = runs
            .iter()
            .filter_map(|steps| steps.iter().find(|step| step.name == name))
            .map(|step| micros(step.dur_ns))
            .collect();
        percentile(&mut values, 50.0)
    }

    /// Create `rounds` worktrees with the `hr` binary, one at a time,
    /// removing each: the steps the agent reported and the wall time of
    /// each `hr create` process, in microseconds.
    fn create_many(
        rig: &Rig,
        stack: &Stack,
        rounds: usize,
        template: bool,
    ) -> (Vec<Vec<Step>>, Vec<f64>) {
        let (mut runs, mut walls) = (Vec::new(), Vec::new());
        for _ in 0..rounds {
            let started = Instant::now();
            let output = rig.hr(&["--json", "create", "--base", "main"], Path::new("/"));
            let wall = started.elapsed();
            assert!(output.status.success(), "{output:?}");
            let reply: Reply = serde_json::from_slice(&output.stdout).unwrap();
            let Reply::Created(created) = reply else { panic!("not a creation") };
            assert_eq!(created.template_hit, template);
            assert_eq!(created.net_requests, 0);
            #[allow(clippy::cast_precision_loss)]
            walls.push(wall.as_nanos() as f64 / 1e3);
            runs.push(created.steps);
            let removed =
                rig.hr(&["remove", "--force", &created.worktree.id.to_string()], Path::new("/"));
            assert!(removed.status.success(), "{removed:?}");
            stack.agent.drain_reaps();
        }
        (runs, walls)
    }

    fn report_creates(what: &str, runs: &[Vec<Step>], walls: &mut [f64]) {
        let names = ["request", "upper", "gitdir", "mount", "index", "reply"];
        let medians: Vec<f64> = names.iter().map(|name| median_us(runs, name)).collect();
        let mut totals: Vec<f64> =
            runs.iter().map(|steps| steps.iter().map(|step| micros(step.dur_ns)).sum()).collect();
        let (agent_p50, agent_p99) = (percentile(&mut totals, 50.0), percentile(&mut totals, 99.0));
        let (wall_p50, wall_p99) = (percentile(walls, 50.0), percentile(walls, 99.0));
        println!(
            "RESULT create.steps.{what} n={} median_us request={:.0} upper={:.0} gitdir={:.0} index={:.0} \
             mount={:.0} reply={:.0} agent_total_us p50={agent_p50:.0} p99={agent_p99:.0} \
             hr_process_wall_us p50={wall_p50:.0} p99={wall_p99:.0} process_and_socket_us_p50={:.0} load={}",
            runs.len(),
            medians[0],
            medians[1],
            medians[2],
            medians[3],
            medians[4],
            medians[5],
            wall_p50 - agent_p50,
            load_average()
        );
    }

    #[test]
    fn the_m1_path_on_the_monorepo_with_its_timings() {
        let Some(rig) = Rig::new("mono", Fixture::Monorepo) else { return };
        let rounds = knob("HR_P7_CREATES", 30);
        let stack = Stack::start(&rig);
        assert_eq!(stack.agent.tier(), TierState::Ready(machine_tier()));
        // What stage A of the ref watch leaves: the pinned ref's commit
        // is live, and its tip is a remote-tracking ref of the volume.
        stack.agent.set_pinned("refs/heads/main", rig.repo.commit, rig.repo.root_tree);
        rig.mark_pushed();
        let root = Path::new("/");

        // Without a template: the native index is on the path.
        let (runs, mut walls) = create_many(&rig, &stack, rounds, false);
        report_creates("native_index", &runs, &mut walls);

        // The bake, as the background worker will do it: the first
        // status of one worktree, through the real hook and this agent,
        // adds the untracked cache; its index becomes the template.
        let baker = rig.hr_json(&["create", "--base", "main", "baker"], root);
        let (baker_id, baker_path) = made(&baker);
        let started = Instant::now();
        let (out, err) = {
            let _baking = stack.agent.begin_bake(baker_id);
            rig.status(&baker_path)
        };
        let bake = started.elapsed();
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        let lifecycle = &stack.agent.deps().lifecycle;
        let baked = std::fs::read(gitdir::index_path(&rig.volume().gitdir(baker_id))).unwrap();
        let key = TemplateKey {
            view: rig.view,
            commit: rig.repo.commit,
            env: lifecycle.template_env().unwrap().key(),
        };
        let stored = lifecycle.templates().store(&key, &baked, Some(&baker_path)).unwrap();
        assert!(stored.has_untracked_cache());
        println!(
            "RESULT template.bake first_status_ms={:.0} index_bytes={} load={}",
            bake.as_secs_f64() * 1e3,
            baked.len(),
            load_average()
        );
        assert!(rig.hr(&["remove", "--force", "baker"], root).status.success());
        stack.agent.drain_reaps();

        // With the template.
        let (runs, mut walls) = create_many(&rig, &stack, rounds, true);
        report_creates("template", &runs, &mut walls);
        println!(
            "RESULT create.stamp_waits total={} creates={}",
            rig.counter(Counter::CreateStampWaits),
            2 * rounds + 1
        );

        // One worktree for the rest: its first status is an empty
        // answer; R0 is the create plus that status.
        let slash_before = rig.counter(Counter::HookAnswersSlash);
        let started = Instant::now();
        let work = rig.hr_json(&["create", "--base", "main", "work"], root);
        let (work_id, work_path) = made(&work);
        let (out, err) = rig.status(&work_path);
        let r0 = started.elapsed();
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        assert_eq!(
            rig.counter(Counter::HookAnswersSlash),
            slash_before,
            "the first status of a worktree made from a template got `/`"
        );
        println!(
            "RESULT r0 create_and_first_status_ms={:.1} (two spawned commands) load={}",
            r0.as_secs_f64() * 1e3,
            load_average()
        );

        // Ten dirty paths below directories of the snapshot.
        let tracked = rig.git.text(&work_path, &["ls-files"]);
        // Plain text files only: a write through a symlink would land
        // somewhere else.
        let nested: Vec<&str> = tracked
            .lines()
            .filter(|path| path.matches('/').count() >= 2)
            .filter(|path| path.ends_with(".md") || path.ends_with(".ts"))
            .filter(|path| {
                std::fs::symlink_metadata(work_path.join(path)).is_ok_and(|meta| meta.is_file())
            })
            .take(10)
            .collect();
        assert_eq!(nested.len(), 10);
        for path in &nested {
            rig.write(&work_path.join(path), "edited by the p7 suite\n");
        }
        let (out, err) = rig.status(&work_path);
        assert_eq!(err, "");
        assert_eq!(out.lines().count(), 10, "{out}");

        // Hook latency at ten dirty paths: the hook binary as git runs
        // it, with a token that is honoured, and the agent's own time
        // for the same answers.
        let queries = knob("HR_P7_HOOK_QUERIES", 300);
        let hook = rig.config.node.bin_dir.join("hr-fsmonitor");
        let token = String::from_utf8(Token::creation(work_id).encode().to_vec()).unwrap();
        let mut hook_wall = Vec::new();
        for _ in 0..queries {
            let started = Instant::now();
            let output = Command::new(&hook)
                .args(["--wt", &work_id.to_string(), "--sock"])
                .arg(rig.socket())
                .args(["2", &token])
                .owner(rig.view.uid, rig.view.gid)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            #[allow(clippy::cast_precision_loss)]
            hook_wall.push(started.elapsed().as_nanos() as f64 / 1e3);
            assert!(output.status.success(), "{output:?}");
            assert!(output.stdout.starts_with(b"hr1:"));
        }
        // The same query without a process: one connection, one frame.
        let mut socket_wall = Vec::new();
        for _ in 0..queries {
            let query = hr_common::frame::FsmonitorQuery {
                worktree: &work_id.to_text(),
                hook_version: 2,
                token: token.as_bytes(),
            };
            let started = Instant::now();
            hr_common::frame::hook_query(&rig.socket(), &query, &mut Vec::new()).unwrap();
            #[allow(clippy::cast_precision_loss)]
            socket_wall.push(started.elapsed().as_nanos() as f64 / 1e3);
        }
        let mut status_wall = Vec::new();
        for _ in 0..20 {
            let started = Instant::now();
            let (out, _) = rig.status(&work_path);
            status_wall.push(started.elapsed().as_secs_f64() * 1e3);
            assert_eq!(out.lines().count(), 10);
        }

        // Add and commit two of them with stock git.
        let started = Instant::now();
        rig.git.ok(&work_path, &["add", nested[0], nested[1]]);
        let add = started.elapsed();
        let started = Instant::now();
        rig.git.ok(&work_path, &["commit", "--quiet", "--message", "p7 suite"]);
        let commit = started.elapsed();
        let (out, _) = rig.status(&work_path);
        assert_eq!(out.lines().count(), 8, "{out}");
        assert_eq!(rig.git.text(&work_path, &["rev-parse", "HEAD^"]), rig.repo.commit.to_string());
        println!(
            "RESULT git.through_hook status_10_dirty_ms p50={:.1} add_2_ms={:.1} commit_ms={:.1} load={}",
            percentile(&mut status_wall, 50.0),
            add.as_secs_f64() * 1e3,
            commit.as_secs_f64() * 1e3,
            load_average()
        );

        // The agent stops; the worktree stays mounted. The event log has
        // the agent's own time for every answer.
        let ignore_checks = rig.counter(Counter::HookIgnoreChecks);
        stack.stop();
        let events = events_of(&rig);
        let mut answer_us: Vec<f64> = events
            .iter()
            .filter(|event| {
                event.op == op::HOOK_ANSWER
                    && event.worktree.as_deref() == Some(work_id.to_string().as_str())
                    && event.fields.get("answer").and_then(serde_json::Value::as_str)
                        == Some("paths")
            })
            .map(|event| micros(event.dur_ns))
            .collect();
        let walked: Vec<u64> = events
            .iter()
            .filter(|event| event.op == op::HOOK_ANSWER)
            .filter_map(|event| event.counters.get(Counter::HookWalkEntries.name()).copied())
            .collect();
        println!(
            "RESULT hook.answer.10_dirty n={} agent_us p50={:.0} p99={:.0} socket_roundtrip_us p50={:.0} \
             p99={:.0} hook_process_us p50={:.0} p99={:.0} walk_entries_max={} ignore_checks={ignore_checks} \
             load={}",
            answer_us.len(),
            percentile(&mut answer_us, 50.0),
            percentile(&mut answer_us, 99.0),
            percentile(&mut socket_wall, 50.0),
            percentile(&mut socket_wall, 99.0),
            percentile(&mut hook_wall, 50.0),
            percentile(&mut hook_wall, 99.0),
            walked.iter().max().copied().unwrap_or(0),
            load_average()
        );
        let create_events: Vec<_> =
            events.iter().filter(|event| event.op == op::WORKTREE_CREATE).collect();
        assert_eq!(create_events.len(), 2 * rounds + 2);
        assert!(create_events.iter().all(|event| event.steps[0].name == "request"));

        // The agent binary over the same volume: start is recovery.
        let log = std::fs::File::create(rig.data.join("hyperrepod.log")).unwrap();
        let mut daemon = Command::new(rig.bins.join("hyperrepod"))
            .arg("--config")
            .arg(&rig.config_file)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while AgentClient::connect(&rig.socket(), Some(Duration::from_secs(5)))
            .and_then(|mut client| client.call(&Request::Hello))
            .is_err()
        {
            assert!(
                Instant::now() < deadline && daemon.try_wait().unwrap().is_none(),
                "hyperrepod did not start: {}",
                std::fs::read_to_string(rig.data.join("hyperrepod.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // No snapfs runs here: the probe cannot finish, so creates are
        // refused as unavailable, and everything else is served.
        let hello = rig.hr_json(&["hello"], root);
        assert!(hello["tier"].is_null(), "{hello}");
        let refused = rig.hr(&["create", "--base", "main"], root);
        assert_eq!(refused.status.code(), Some(6), "{refused:?}");
        assert!(String::from_utf8_lossy(&refused.stderr).starts_with("hr: agent.tier_unavailable"));
        // The worktree was found mounted and was not mounted again; its
        // epoch goes on, so git's token from before the restart is
        // honoured: the same eight paths, and no `/`.
        let listed = rig.hr_json(&["list"], root);
        assert_eq!(listed["worktrees"][0]["state"], "live");
        let (out, err) = rig.status(&work_path);
        assert_eq!(err, "");
        assert_eq!(out.lines().count(), 8, "{out}");
        assert!(rig.counter(Counter::HookQueries) >= 1);
        assert_eq!(rig.counter(Counter::HookAnswersSlash), 0, "{:?}", slash_answers(&rig));
        assert_eq!(rig.counter(Counter::HookErrors), 0);
        let health = rig.hr_json_any(&["status", "work"], root);
        assert_eq!(health["status"]["trusted"], true);
        assert_eq!(health["status"]["health"]["snapfs_up"], false);
        // A second agent is refused by the node state lock.
        let second = Command::new(rig.bins.join("hyperrepod"))
            .arg("--config")
            .arg(&rig.config_file)
            .output()
            .unwrap();
        assert!(!second.status.success());
        assert!(
            String::from_utf8_lossy(&second.stderr).contains("another hyperrepod holds"),
            "{second:?}"
        );
        // The removal is served by the binary and finished by its reap
        // worker.
        let removed = rig.hr(&["remove", "--force", "work"], root);
        assert!(removed.status.success(), "{removed:?}");
        rig.wait_gone(work_id);
        daemon.kill().unwrap();
        daemon.wait().unwrap();
        rig.assert_no_mounts();
    }
}
