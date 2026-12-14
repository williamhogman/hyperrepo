//! The lifecycle on real overlays: Linux, root.
//!
//! Run by `scripts/vm-test.sh --root` in the test VM. The lower of
//! every overlay is a plain directory that stands in for a snapshot: a
//! checkout of a fixture commit whose files carry the values of the stat
//! contract that a plain file system can carry (owner, mode,
//! modification time; not inode number, not change time). Uppers are on
//! ext4 under `/var/lib/hyperrepo/p6-worktree`, mount points under
//! `/tmp/hr-p6-worktree-*`.
//!
//! Every test prints `SKIPPED` and returns where it cannot run.
//!
//! As root of a user namespace of one identity (an unprivileged user namespace,
//! `unshare -Urm`) the suite runs in the tier that machine
//! gives: the worktrees belong to the one owner there is, overlays mount
//! with the rootless options and the attributes are `user.overlay.*`. A
//! test of what only the privileged tier has prints `SKIPPED` there, and
//! what is true only there has a test of its own. On real root nothing
//! differs from before.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(not(target_os = "linux"))]
#[test]
fn the_overlay_suite_needs_linux() {
    println!("{}", hr_testkit::privilege::skip_unless(false, "Linux and root").unwrap());
}

#[cfg(target_os = "linux")]
mod support;

#[cfg(target_os = "linux")]
// `clock_gettime`, `lgetxattr` and `utimensat`: std has none of them.
#[allow(unsafe_code)]
mod linux {
    use std::ffi::{CString, OsString};
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use hr_api::Config;
    use hr_api::control::{Severity, Step, WorktreeRef};
    use hr_api::event::MemorySink;
    use hr_common::clock::{BootId, Clock};
    use hr_common::error::Classify;
    use hr_common::{
        Counter, Counters, Slot, SnapshotId, Stamp, Tier, Token, View, WorktreeId, WorktreeState,
    };
    use hr_core::{EntryKind, Oid};
    use hr_index::Index;
    use hr_store::{TreeSnapshot, TreeStore};
    use hr_testkit::mounts::MountTable;
    use hr_testkit::privilege::{Namespace, Privileges, owner_here, skip_unless};
    use hr_track::answer::Paths;
    use hr_track::judge::{EpochBinding, TrackState};
    use hr_track::rules::{self, Inputs, Outcome, RuleOptions};
    use hr_track::seen::{Opened, SeenFile};
    use hr_track::unvouched::{UnvouchedCache, UnvouchedNames};
    use hr_track::upper::linux::{KernelXattrs, XattrNamespace};
    use hr_track::upper::{BaseDirs, DirUpper};
    use hr_track::{SeenSet, TrackError};
    use hr_worktree::git::{GitCall, GitError, GitOutput, GitRunner};
    use hr_worktree::gitdir;
    use hr_worktree::lifecycle::{
        Attached, CreateSpec, Deps, Reaped, SALVAGE_DELETED, eject, salvage,
    };
    use hr_worktree::mount::linux::KernelMounter;
    use hr_worktree::mount::{Mounter, OverlaySpec};
    use hr_worktree::template::{self, TemplateKey};
    use hr_worktree::{Lifecycle, Record, doctor};

    use crate::support::{
        Git, Repo, commit_of, import_trees, path_of, quiet_hook, small_repo, text,
    };

    /// Where this package keeps data in the VM.
    const DATA: &str = "/var/lib/hyperrepo/p6-worktree";

    /// The owner of the fixture's worktrees on real root: the default
    /// of the configuration.
    const WANTED: (u32, u32) = (1000, 1000);

    /// The view of the fixture's worktrees: of [`WANTED`] where every
    /// owner exists, of the one owner there is in a user namespace of
    /// one identity.
    static VIEW: std::sync::LazyLock<View> = std::sync::LazyLock::new(|| {
        let (uid, gid) = owner_here(WANTED);
        View { contract: 1, uid, gid }
    });

    /// The tier this machine gives a worktree: privileged on real root,
    /// rootless as root of a user namespace.
    fn tier() -> Tier {
        if Namespace::detect().one_identity() { Tier::Rootless } else { Tier::Privileged }
    }

    /// The namespace of the overlay attributes in [`tier`].
    fn xattrs() -> XattrNamespace {
        match tier() {
            Tier::Privileged => XattrNamespace::Trusted,
            Tier::Rootless => XattrNamespace::User,
        }
    }

    /// The clocks of the machine.
    #[derive(Debug, Clone, Copy)]
    struct SystemClock {
        boot_id: BootId,
    }

    impl SystemClock {
        fn new() -> SystemClock {
            let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
            let hex: String = text.chars().filter(char::is_ascii_hexdigit).collect();
            SystemClock { boot_id: BootId(u128::from_str_radix(&hex, 16).unwrap().to_be_bytes()) }
        }

        fn read(clock: libc::clockid_t) -> u64 {
            let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: `time` is a valid timespec for the kernel to fill,
            // and both clock ids exist on every Linux this suite runs on.
            let status = unsafe { libc::clock_gettime(clock, &raw mut time) };
            assert_eq!(status, 0, "clock_gettime failed");
            u64::try_from(time.tv_sec).unwrap() * 1_000_000_000
                + u64::try_from(time.tv_nsec).unwrap()
        }
    }

    impl Clock for SystemClock {
        fn realtime_ns(&self) -> u64 {
            Self::read(libc::CLOCK_REALTIME)
        }

        fn boottime_ns(&self) -> u64 {
            Self::read(libc::CLOCK_BOOTTIME)
        }

        fn boot_id(&self) -> BootId {
            self.boot_id
        }
    }

    /// Whether `path` has the overlay origin attribute.
    fn has_origin(path: &Path) -> bool {
        let (path, name) = (
            CString::new(path.as_os_str().as_bytes()).unwrap(),
            CString::new(match tier() {
                Tier::Privileged => "trusted.overlay.origin",
                Tier::Rootless => "user.overlay.origin",
            })
            .unwrap(),
        );
        // SAFETY: both strings are NUL-terminated and live across the
        // call; a null buffer of length 0 asks for the size only.
        unsafe { libc::lgetxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) >= 0 }
    }

    /// Set the modification time of `path` to a whole second, without
    /// following a symlink.
    fn set_mtime(path: &Path, seconds: i64) {
        let c = CString::new(path.as_os_str().as_bytes()).unwrap();
        let time = libc::timespec { tv_sec: seconds, tv_nsec: 0 };
        let times = [time, time];
        // SAFETY: `c` is a NUL-terminated path and `times` an array of
        // two timespecs, both alive across the call.
        let status = unsafe {
            libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW)
        };
        assert_eq!(status, 0, "utimensat {}", path.display());
    }

    /// Give the files of a plain checkout the contract's values, as far
    /// as a plain file system carries them: the view's owner and the
    /// clean modification time of every file, symlink and directory.
    /// Returns the number of files and symlinks.
    fn carry_contract(trees: &TreeSnapshot, tree: &Oid, dir: &Path) -> u64 {
        let mut files = 0;
        for entry in trees.get(tree).unwrap().iter() {
            let entry = entry.unwrap();
            let path = dir.join(path_of(entry.name()));
            if entry.kind() == EntryKind::Tree {
                files += carry_contract(trees, entry.oid(), &path);
            } else {
                std::os::unix::fs::lchown(&path, Some(VIEW.uid), Some(VIEW.gid)).unwrap();
                set_mtime(&path, hr_core::clean_mtime(entry.oid()));
                files += 1;
            }
        }
        std::os::unix::fs::lchown(dir, Some(VIEW.uid), Some(VIEW.gid)).unwrap();
        set_mtime(dir, hr_core::clean_mtime(tree));
        files
    }

    /// The directories of a plain directory tree: what a redirected
    /// upper directory merges with.
    #[derive(Debug)]
    struct DirBase(PathBuf);

    impl BaseDirs for DirBase {
        fn subdirectories(
            &self,
            base_dir: &[u8],
            visit: &mut dyn FnMut(&[u8]),
        ) -> Result<(), TrackError> {
            fn below(dir: &Path, relative: &mut Vec<u8>, visit: &mut dyn FnMut(&[u8])) {
                let Ok(entries) = std::fs::read_dir(dir) else { return };
                let mut names: Vec<OsString> = entries
                    .flatten()
                    .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                    .map(|entry| entry.file_name())
                    .collect();
                names.sort();
                for name in names {
                    let length = relative.len();
                    if length != 0 {
                        relative.push(b'/');
                    }
                    relative.extend_from_slice(name.as_bytes());
                    visit(relative);
                    below(&dir.join(&name), relative, visit);
                    relative.truncate(length);
                }
            }
            below(&self.0.join(path_of(base_dir)), &mut Vec::new(), visit);
            Ok(())
        }
    }

    /// Which commit a rig serves.
    enum Fixture {
        /// The hand-made repository with every kind of entry.
        Small,
        /// A generated history of this many files.
        Generated(usize),
    }

    /// One volume on the VM with real mounts.
    struct Rig {
        data: PathBuf,
        mounts: PathBuf,
        config: Config,
        git: Arc<Git>,
        clock: Arc<SystemClock>,
        counters: Arc<Counters>,
        events: Arc<MemorySink>,
        trees: Arc<TreeStore>,
        repo: Repo,
        lower: PathBuf,
        before: MountTable,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            cleanup(&self.mounts, &self.data);
        }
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

    impl Rig {
        fn new(name: &str) -> Option<Rig> {
            Rig::with(name, &Fixture::Small)
        }

        /// A rig, or `None` after printing why not.
        fn with(name: &str, fixture: &Fixture) -> Option<Rig> {
            let found = Privileges::detect();
            if let Some(why) = skip_unless(found.linux && found.root, "Linux and root") {
                println!("{why}");
                return None;
            }
            let unique = format!("{name}-{}", std::process::id());
            let data = PathBuf::from(DATA).join(&unique);
            let mounts = PathBuf::from(format!("/tmp/hr-p6-worktree-{unique}"));
            cleanup(&mounts, &data);
            let before = MountTable::snapshot();
            std::fs::create_dir_all(&data).unwrap();
            std::fs::create_dir_all(&mounts).unwrap();

            // The source repository and the node mirror, as root.
            let root_git = Git::new();
            let source = data.join("source");
            let repo = match fixture {
                Fixture::Small => small_repo(&root_git, &source),
                Fixture::Generated(files) => {
                    hr_testkit::generate_fixture(
                        &source,
                        &hr_testkit::FixtureConfig { seed: 0x6872_7774, files: *files, commits: 6 },
                    )
                    .unwrap();
                    commit_of(&root_git, &source, "HEAD")
                }
            };
            let mut config = Config::default();
            config.node.state_dir = data.join("node");
            config.node.run_dir = mounts.join("run");
            config.node.slot_root = mounts.join("wt");
            config.node.bin_dir = data.join("bin");
            config.volume.path = data.join("volume");
            config.repo.owner_uid = VIEW.uid;
            config.repo.owner_gid = VIEW.gid;
            let mirror = config.node_layout().mirror();
            std::fs::create_dir_all(mirror.parent().unwrap()).unwrap();
            root_git.ok(&data, &["clone", "--quiet", "--bare", &text(&source), &text(&mirror)]);
            let trees = import_trees(&root_git, &repo, &config.node_layout().trees());
            quiet_hook(&config.node.bin_dir);

            // The snapshot: a plain checkout on ext4 with the contract's
            // values, at the path snapfs would serve it.
            let snapshot = SnapshotId { view: *VIEW, commit: repo.commit };
            let lower = data.join("lower");
            std::fs::create_dir_all(&lower).unwrap();
            let prefix = format!("--prefix={}/", lower.display());
            let scratch_index = [("GIT_INDEX_FILE", OsString::from(data.join("lower.index")))];
            for args in [
                &["read-tree", &repo.commit.to_string()][..],
                &["checkout-index", "--all", &prefix],
            ] {
                let output = root_git.output(&source, args, &scratch_index);
                assert!(output.success(), "{output:?}");
            }
            carry_contract(&trees.snapshot(), &repo.root_tree, &lower);
            let served = config.run_layout().snapshot(&snapshot);
            std::fs::create_dir_all(served.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&lower, &served).unwrap();

            Some(Rig {
                data,
                mounts,
                config,
                git: Arc::new(Git::as_user(VIEW.uid, VIEW.gid)),
                clock: Arc::new(SystemClock::new()),
                counters: Arc::new(Counters::new()),
                events: Arc::new(MemorySink::default()),
                trees: Arc::new(trees),
                repo,
                lower,
                before,
            })
        }

        fn lifecycle(&self) -> Lifecycle {
            self.lifecycle_with(self.git.clone())
        }

        fn lifecycle_with(&self, git: Arc<dyn GitRunner>) -> Lifecycle {
            Lifecycle::new(Deps {
                config: self.config.clone(),
                mounter: Arc::new(KernelMounter),
                git,
                trees: self.trees.clone(),
                clock: self.clock.clone(),
                counters: self.counters.clone(),
                events: self.events.clone(),
            })
        }

        fn spec(&self) -> CreateSpec {
            CreateSpec {
                tier: tier(),
                snapshot: SnapshotId { view: *VIEW, commit: self.repo.commit },
                root_tree: self.repo.root_tree,
                branch: None,
                name: None,
                link: None,
            }
        }

        fn slot_path(&self, number: u16) -> PathBuf {
            Slot::new(number).unwrap().path(&self.config.node.slot_root)
        }

        fn upper(&self, id: WorktreeId) -> PathBuf {
            hr_common::VolumeLayout::of_volume(&self.config.volume.path).upper(id)
        }

        fn gitdir(&self, id: WorktreeId) -> PathBuf {
            hr_common::VolumeLayout::of_volume(&self.config.volume.path).gitdir(id)
        }

        fn volume(&self) -> hr_common::VolumeLayout {
            hr_common::VolumeLayout::of_volume(&self.config.volume.path)
        }

        fn record(&self, id: WorktreeId) -> Record {
            Record::decode(&std::fs::read(self.volume().record(id)).unwrap()).unwrap()
        }

        /// The line of the mount table for a path, if it is a mount.
        fn mount_line(&self, point: &Path) -> Option<String> {
            let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
            table
                .lines()
                .rev()
                .find(|line| line.split(' ').nth(4) == Some(point.to_str().unwrap()))
                .map(str::to_owned)
        }

        /// `git status` in a worktree, as its owner: stdout and stderr.
        fn status(&self, worktree: &Path, hook: bool) -> (String, String) {
            let mut args = vec!["status", "--porcelain=v2", "--untracked-files=all"];
            if !hook {
                args.splice(0..0, ["-c", "core.fsmonitor=false"]);
            }
            let output = self.git.output(worktree, &args, &[]);
            assert!(output.success(), "{output:?}");
            (String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
        }

        /// Make HEAD reachable from a remote-tracking ref, as the agent's
        /// ref watch does with stock git, so that the guard sees it
        /// pushed.
        fn mark_pushed(&self) {
            let common = self.volume().common_dir();
            let commit = self.repo.commit.to_string();
            self.git.ok(&common, &["update-ref", "refs/remotes/origin/main", &commit]);
        }

        /// The test is over: nothing may be left mounted.
        fn finish(self, lifecycle: &Lifecycle) {
            for record in lifecycle.list().unwrap() {
                if let Ok(removal) = lifecycle.remove(record.id, true)
                    && let Some(job) = removal.reap
                {
                    reap_to_the_end(lifecycle, &job);
                }
            }
            let leaked: Vec<PathBuf> = self
                .before
                .leaked_since()
                .into_iter()
                .filter(|point| point.starts_with(&self.mounts))
                .collect();
            assert!(leaked.is_empty(), "mounts left: {leaked:?}");
        }
    }

    /// Print every process that has a file, a working directory or a
    /// root below `path`: who keeps a mount busy.
    fn who_is_inside(path: &Path) {
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
            let mut links = vec![entry.path().join("cwd"), entry.path().join("root")];
            if let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) {
                links.extend(fds.flatten().map(|fd| fd.path()));
            }
            for link in links {
                if let Ok(target) = std::fs::read_link(&link)
                    && target.starts_with(path)
                {
                    let command =
                        std::fs::read_to_string(entry.path().join("cmdline")).unwrap_or_default();
                    println!(
                        "BUSY {pid} {} -> {} ({})",
                        link.display(),
                        target.display(),
                        command.replace('\0', " ")
                    );
                }
            }
        }
    }

    /// Finish a removal that must end in a deletion. Run beside other
    /// tests, a worktree can be condemned first: a process of another
    /// test that made itself a private copy of the mount table while
    /// this worktree was mounted keeps its overlay alive until it exits.
    fn reap_to_the_end(lifecycle: &Lifecycle, job: &hr_worktree::lifecycle::ReapJob) -> Reaped {
        let reaped = lifecycle.reap(job).unwrap();
        if reaped != Reaped::Condemned {
            return reaped;
        }
        for _ in 0..1_000 {
            if lifecycle.delete_condemned().unwrap() != 0 {
                return Reaped::Deleted;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Reaped::Condemned
    }

    /// Attach, and try again while the only refusal is an overlay that
    /// is alive out of sight: run beside other tests, a process of
    /// another test can hold a private copy of a mount this test just
    /// unmounted, until it exits.
    fn attach(lifecycle: &Lifecycle, id: Option<WorktreeId>) -> Vec<Attached> {
        let mut outcomes = lifecycle.attach(id).unwrap();
        for _ in 0..1_000 {
            let waiting = outcomes.iter().any(|outcome| {
                matches!(outcome, Attached::Refused(_, why) if why.starts_with("worktree.overlay_alive"))
            });
            if !waiting {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            outcomes = lifecycle.attach(id).unwrap();
        }
        outcomes
    }

    /// The median of a step over runs, in microseconds.
    fn median_us(runs: &[Vec<Step>], name: &str) -> f64 {
        let mut values: Vec<u64> = runs
            .iter()
            .filter_map(|steps| steps.iter().find(|step| step.name == name))
            .map(|step| step.dur_ns)
            .collect();
        values.sort_unstable();
        values.get(values.len() / 2).map_or(0.0, |ns| *ns as f64 / 1_000.0)
    }

    fn load_average() -> String {
        std::fs::read_to_string("/proc/loadavg").unwrap_or_default().trim().to_owned()
    }

    fn knob(name: &str, default: u64) -> u64 {
        std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
    }

    #[test]
    fn create_mounts_an_overlay_that_stock_git_accepts() {
        let Some(rig) = Rig::new("create") else { return };
        let lifecycle = rig.lifecycle();
        let link = rig.mounts.join("link");
        let created =
            lifecycle.create(&CreateSpec { link: Some(link.clone()), ..rig.spec() }).unwrap();
        let record = created.record;
        let id = record.id;
        let slot = rig.slot_path(0);
        assert_eq!(std::fs::read_link(&link).unwrap(), slot);

        // The fixed options, through the new mount API.
        let line = rig.mount_line(&slot).unwrap();
        println!("mountinfo: {line}");
        let (mount, superblock) = line.split_once(" - ").unwrap();
        assert!(mount.contains("nosuid") && mount.contains("nodev"), "{line}");
        assert!(superblock.starts_with("overlay overlay "), "{line}");
        // The option that tells the tiers apart: each tier has its own
        // and never the other's.
        let (own, other) = match tier() {
            Tier::Privileged => ("redirect_dir=on", ",userxattr"),
            Tier::Rootless => (",userxattr", "redirect_dir=on"),
        };
        for option in [
            format!("upperdir={}", rig.upper(id).display()),
            format!("workdir={}", rig.volume().work(id).display()),
            own.to_owned(),
        ] {
            assert!(superblock.contains(&option), "{option} not in {line}");
        }
        for never in ["volatile", "metacopy=on", "index=on", other] {
            assert!(!superblock.contains(never), "{never} in {line}");
        }
        let info = KernelMounter.mounted(&slot).unwrap().unwrap();
        assert_eq!(info.fs_type, "overlay");
        assert_eq!(info.upper, Some(rig.upper(id)));
        assert!(KernelMounter.overlay_alive(&slot).unwrap());
        assert!(KernelMounter.mounted(&rig.slot_path(1)).unwrap().is_none());
        // A second overlay over the slot is refused, not stacked.
        let again = KernelMounter.mount_overlay(&OverlaySpec {
            target: slot.clone(),
            lower: rig.lower.clone(),
            upper: rig.upper(id),
            work: rig.volume().work(id),
            tier: tier(),
        });
        assert_eq!(again.unwrap_err().code(), "mount.busy");

        // A clean path reports the contract's values, a top-level
        // directory the upper's own owner, mode and time.
        let readme = std::fs::symlink_metadata(slot.join("README.md")).unwrap();
        let trees = rig.trees.snapshot();
        let entry = trees.lookup(&rig.repo.root_tree, b"README.md").unwrap().unwrap();
        assert_eq!(readme.mtime(), hr_core::clean_mtime(entry.oid()));
        assert_eq!((readme.uid(), readme.gid()), (VIEW.uid, VIEW.gid));
        let docs = std::fs::symlink_metadata(slot.join("docs")).unwrap();
        let tree = trees.lookup(&rig.repo.root_tree, b"docs").unwrap().unwrap();
        assert_eq!(docs.mtime(), hr_core::clean_mtime(tree.oid()));
        assert_eq!((docs.uid(), docs.gid(), docs.mode() & 0o7777), (VIEW.uid, VIEW.gid, 0o755));
        assert_eq!(std::fs::read(slot.join("src/lib/deep/mod.rs")).unwrap(), b"pub fn deep() {}\n");

        // Stock git, as the worktree's owner.
        let git = &rig.git;
        assert_eq!(git.text(&slot, &["rev-parse", "--show-toplevel"]), text(&slot));
        assert_eq!(git.text(&slot, &["rev-parse", "HEAD"]), rig.repo.commit.to_string());
        let listed = git.text(&slot, &["worktree", "list", "--porcelain"]);
        let entry = listed
            .split("\n\n")
            .find(|entry| entry.starts_with(&format!("worktree {}", slot.display())))
            .unwrap_or_else(|| panic!("{listed}"));
        assert!(entry.contains("\ndetached") && entry.contains("\nlocked "), "{entry}");
        let fsck = git.output(&slot, &["fsck", "--no-dangling"], &[]);
        assert!(fsck.success() && fsck.stdout.is_empty(), "{fsck:?}");
        // The responder answers "nothing changed": status is clean and
        // writes nothing.
        let index = gitdir::index_path(&rig.gitdir(id));
        let before = std::fs::read(&index).unwrap();
        assert_eq!(rig.status(&slot, true), (String::new(), String::new()));
        assert_eq!(std::fs::read(&index).unwrap(), before, "a clean status wrote the index");
        let prune = git.output(&slot, &["worktree", "prune", "--verbose", "--expire=now"], &[]);
        assert!(prune.success() && prune.stdout.is_empty() && prune.stderr.is_empty(), "{prune:?}");

        // Doctor finds nothing wrong.
        let findings = doctor::run(&lifecycle).unwrap();
        let wrong: Vec<_> =
            findings.iter().filter(|finding| finding.severity == Severity::Failure).collect();
        assert!(wrong.is_empty(), "{wrong:#?}");

        // A write lands in the upper, and git sees it when it looks.
        std::fs::write(slot.join("docs/new.md"), "new\n").unwrap();
        assert_eq!(std::fs::read(rig.upper(id).join("docs/new.md")).unwrap(), b"new\n");
        assert_eq!(rig.status(&slot, false).0, "? docs/new.md\n");
        assert_eq!(lifecycle.find(&WorktreeRef::Path(link.join("docs"))).unwrap().id, id);

        // Guarded removal refuses on the untracked file, and on an
        // unpushed HEAD once the file is gone.
        assert_eq!(lifecycle.remove(id, false).unwrap_err().code(), "worktree.work_exists");
        std::fs::remove_file(slot.join("docs/new.md")).unwrap();
        let unpushed = lifecycle.remove(id, false).unwrap_err();
        assert!(unpushed.to_string().contains("origin"), "{unpushed}");
        assert!(rig.mount_line(&slot).is_some());
        rig.mark_pushed();
        let removal = lifecycle.remove(id, false).unwrap();
        assert!(rig.mount_line(&slot).is_none());
        assert!(rig.mount_line(&rig.config.run_layout().hold(id)).is_some());
        assert!(link.symlink_metadata().is_err());
        // The file that was made and deleted after creation changed the
        // upper before the guard: the reaper deletes.
        assert_eq!(reap_to_the_end(&lifecycle, &removal.reap.unwrap()), Reaped::Deleted);
        assert!(!rig.volume().worktree(id).exists() && !rig.gitdir(id).exists());
        assert!(rig.mount_line(&rig.config.run_layout().hold(id)).is_none());
        let listed = git.text(&rig.volume().common_dir(), &["worktree", "list", "--porcelain"]);
        assert!(!listed.contains(&text(&slot)), "{listed}");
        rig.finish(&lifecycle);
    }

    #[test]
    fn the_native_index_equals_a_stock_refresh_through_the_mount() {
        let Some(rig) = Rig::with("refresh", &Fixture::Generated(400)) else { return };
        let lifecycle = rig.lifecycle();
        let id = lifecycle.create(&rig.spec()).unwrap().record.id;
        let slot = rig.slot_path(0);
        let index = gitdir::index_path(&rig.gitdir(id));
        let native = std::fs::read(&index).unwrap();

        // Stock git looks at every file through the mount and writes
        // what it saw.
        let refresh = rig.git.output(
            &slot,
            &["-c", "core.fsmonitor=false", "update-index", "--really-refresh"],
            &[],
        );
        assert!(refresh.success() && refresh.stdout.is_empty(), "{refresh:?}");
        let refreshed = std::fs::read(&index).unwrap();
        let (ours, stock) = (Index::parse(&native).unwrap(), Index::parse(&refreshed).unwrap());
        assert_eq!(ours.entry_count(), stock.entry_count());
        let (mut ours, mut stock) = (ours.entries(), stock.entries());
        let (mut compared, mut inode, mut ctime, mut device) = (0, 0, 0, 0);
        while let (Some(native), Some(stock)) = (ours.next(), stock.next()) {
            // Every field a plain lower can carry is equal.
            assert_eq!(native.path, stock.path);
            let what = String::from_utf8_lossy(native.path).into_owned();
            assert_eq!(
                (native.mode, native.oid, native.flags),
                (stock.mode, stock.oid, stock.flags),
                "{what}"
            );
            assert_eq!(native.stat.mtime_sec, stock.stat.mtime_sec, "{what}");
            assert_eq!(native.stat.mtime_nsec, stock.stat.mtime_nsec, "{what}");
            assert_eq!(native.stat.size, stock.stat.size, "{what}");
            assert_eq!(
                (native.stat.uid, native.stat.gid),
                (stock.stat.uid, stock.stat.gid),
                "{what}"
            );
            // These three are snapfs's to supply: a plain directory has
            // its own inode numbers and change times, and the index
            // stores device 0 by contract.
            inode += u32::from(native.stat.ino != stock.stat.ino);
            ctime += u32::from(native.stat.ctime_sec != stock.stat.ctime_sec);
            device += u32::from(native.stat.dev != stock.stat.dev);
            compared += 1;
        }
        println!(
            "RESULT index.refresh entries={compared} equal_fields=path,mode,oid,flags,mtime,size,uid,gid \
             not_comparable_on_a_plain_lower: ino_differs={inode} ctime_differs={ctime} dev_differs={device}"
        );
        assert!(compared >= 300, "{compared}");
        // And git found no file modified.
        assert_eq!(rig.status(&slot, false), (String::new(), String::new()));
        rig.finish(&lifecycle);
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

    /// Zero the device word of every stat record in an index's untracked
    /// cache: the device of an overlay belongs to one mount, git stores
    /// it and never compares it. Returns the number of records.
    fn mask_untracked_devices(index: &mut [u8]) -> usize {
        let (start, end) = {
            let parsed = Index::parse(index).unwrap();
            let extension =
                parsed.extensions().find(|extension| extension.signature == *b"UNTR").unwrap();
            (extension.offset, extension.offset + extension.data.len())
        };
        let be32 = |index: &[u8], at: usize| {
            u32::from_be_bytes([index[at], index[at + 1], index[at + 2], index[at + 3]]) as usize
        };
        let skip_string = |index: &[u8], at: usize| {
            at + index[at..].iter().position(|byte| *byte == 0).unwrap() + 1
        };
        let mut at = start;
        let (ident, used) = varint(&index[at..]);
        at += used + ident;
        // Two stat records (info/exclude, core.excludesFile), the flags.
        let mut stats = vec![at, at + 36];
        at += 36 + 36 + 4 + 20 + 20;
        at = skip_string(index, at);
        let (directories, used) = varint(&index[at..]);
        at += used;
        for _ in 0..directories {
            let (untracked, used) = varint(&index[at..]);
            at += used;
            let (_subdirectories, used) = varint(&index[at..]);
            at += used;
            for _ in 0..=untracked {
                at = skip_string(index, at);
            }
        }
        // Three bitmaps: valid, check-only, with an ignore file id. The
        // first says how many stat records follow.
        let mut valid = 0;
        for bitmap in 0..3 {
            let words = be32(index, at + 4);
            let word = |index: &[u8], number: usize| {
                let at = at + 8 + number * 8;
                u64::from_be_bytes(index[at..at + 8].try_into().unwrap())
            };
            if bitmap == 0 {
                let mut number = 0;
                while number < words {
                    let header = word(index, number);
                    let (run, literals) = ((header >> 1) & 0xffff_ffff, (header >> 33) as usize);
                    if header & 1 == 1 {
                        valid += usize::try_from(run).unwrap() * 64;
                    }
                    for literal in 1..=literals {
                        valid += word(index, number + literal).count_ones() as usize;
                    }
                    number += 1 + literals;
                }
            }
            at += 8 + words * 8 + 4;
        }
        stats.extend((0..valid).map(|record| at + record * 36));
        assert!(at + valid * 36 <= end, "the untracked cache is not laid out as expected");
        for stat in &stats {
            index[stat + 16..stat + 20].fill(0);
        }
        stats.len()
    }

    /// The count git's trace reports for a key of the untracked cache.
    fn trace_count(trace: &Path, key: &str) -> Option<u64> {
        let text = std::fs::read_to_string(trace).ok()?;
        let needle = format!("\"key\":\"{key}\",\"value\":\"");
        let line = text.lines().find(|line| line.contains(&needle))?;
        let rest = &line[line.find(&needle)? + needle.len()..];
        rest[..rest.find('"')?].parse().ok()
    }

    #[test]
    fn a_patched_template_equals_the_index_stock_git_bakes_at_that_slot() {
        let Some(rig) = Rig::with("template", &Fixture::Generated(400)) else { return };
        let lifecycle = rig.lifecycle();
        let record = lifecycle.create(&rig.spec()).unwrap().record;
        let id = record.id;
        let slot = rig.slot_path(0);
        let gitdir = rig.gitdir(id);
        let index = gitdir::index_path(&gitdir);
        let bake = |at: &Path| {
            let status = rig.git.output(
                at,
                &["status", "--porcelain=v2"],
                &[("GIT_OPTIONAL_LOCKS", OsString::from("1"))],
            );
            assert!(
                status.success() && status.stdout.is_empty() && status.stderr.is_empty(),
                "{status:?}"
            );
            std::fs::read(&index).unwrap()
        };

        // What stock git bakes at the worktree's own slot.
        let mut baked_here = bake(&slot);

        // The same upper and lower at the template slot, with the
        // native index of the placeholder id: the bake of a template.
        let overlay = |target: &Path| OverlaySpec {
            target: target.to_path_buf(),
            lower: rig.config.run_layout().snapshot(&record.snapshot()),
            upper: rig.upper(id),
            work: rig.volume().work(id),
            tier: tier(),
        };
        KernelMounter.unmount(&slot).unwrap();
        let template_slot = Slot::TEMPLATE.path(&rig.config.node.slot_root);
        std::fs::create_dir_all(&template_slot).unwrap();
        gitdir::set_slot_path(&gitdir, &template_slot, Some((VIEW.uid, VIEW.gid))).unwrap();
        let placeholder = template::native_index(
            &rig.trees.snapshot(),
            &rig.repo.root_tree,
            *VIEW,
            &Token::creation(WorktreeId::PLACEHOLDER),
        )
        .unwrap();
        template::write_index_file(&index, &placeholder).unwrap();
        KernelMounter.mount_overlay(&overlay(&template_slot)).unwrap();
        let baked_template = bake(&template_slot);
        KernelMounter.unmount(&template_slot).unwrap();

        // Stored, and delivered for the worktree at its slot.
        let key = TemplateKey {
            view: *VIEW,
            commit: rig.repo.commit,
            env: lifecycle.template_env().unwrap().key(),
        };
        let stored =
            lifecycle.templates().store(&key, &baked_template, Some(&template_slot)).unwrap();
        assert!(stored.has_untracked_cache());
        stored.deliver(&index, &slot, id).unwrap();
        std::os::unix::fs::chown(&index, Some(VIEW.uid), Some(VIEW.gid)).unwrap();
        let mut patched = std::fs::read(&index).unwrap();

        // INV-INDEX-EQUIV, third part. The one field that belongs to a
        // mount, the device of each directory, is not compared: git
        // stores it and never reads it.
        assert_eq!(patched.len(), baked_here.len());
        let raw = patched.iter().zip(&baked_here).filter(|(a, b)| a != b).count();
        let records = mask_untracked_devices(&mut patched);
        assert_eq!(mask_untracked_devices(&mut baked_here), records);
        println!(
            "RESULT template.patch index_bytes={} untracked_cache_stat_records={records} \
             bytes_differing_before_the_device_mask={raw} after=0",
            patched.len()
        );
        assert!(patched == baked_here, "a patched template differs from a bake at that slot");

        // Back at its slot with the delivered index: the first status is
        // clean, opens no directory and writes nothing.
        gitdir::set_slot_path(&gitdir, &slot, Some((VIEW.uid, VIEW.gid))).unwrap();
        KernelMounter.mount_overlay(&overlay(&slot)).unwrap();
        let delivered = std::fs::read(&index).unwrap();
        let trace = rig.data.join("trace.json");
        std::fs::write(&trace, b"").unwrap();
        std::os::unix::fs::chown(&trace, Some(VIEW.uid), Some(VIEW.gid)).unwrap();
        let status = rig.git.output(
            &slot,
            &["status", "--porcelain=v2"],
            &[
                ("GIT_OPTIONAL_LOCKS", OsString::from("1")),
                ("GIT_TRACE2_EVENT", OsString::from(&trace)),
                ("GIT_TRACE2_EVENT_NESTING", OsString::from("10")),
            ],
        );
        assert!(
            status.success() && status.stdout.is_empty() && status.stderr.is_empty(),
            "{status:?}"
        );
        assert_eq!(std::fs::read(&index).unwrap(), delivered, "the first status wrote the index");
        let opened = trace_count(&trace, "opendir");
        println!("RESULT template.first_status opendir={opened:?} index_writes=0");
        assert_eq!(opened, Some(0), "the first status read directories");

        // The lifecycle delivers the same template to a new worktree at
        // another slot, and stock git takes it too.
        let second = lifecycle.create(&rig.spec()).unwrap();
        assert!(second.template_hit);
        let other = rig.slot_path(1);
        let other_index = gitdir::index_path(&rig.gitdir(second.record.id));
        let delivered = std::fs::read(&other_index).unwrap();
        assert_eq!(delivered.len(), baked_template.len());
        std::fs::write(&trace, b"").unwrap();
        let status = rig.git.output(
            &other,
            &["status", "--porcelain=v2"],
            &[
                ("GIT_OPTIONAL_LOCKS", OsString::from("1")),
                ("GIT_TRACE2_EVENT", OsString::from(&trace)),
                ("GIT_TRACE2_EVENT_NESTING", OsString::from("10")),
            ],
        );
        assert!(
            status.success() && status.stdout.is_empty() && status.stderr.is_empty(),
            "{status:?}"
        );
        let rewritten = std::fs::read(&other_index).unwrap() != delivered;
        println!(
            "RESULT template.other_upper first_status opendir={:?} index_rewritten={rewritten}",
            trace_count(&trace, "opendir")
        );
        rig.finish(&lifecycle);
    }

    /// The answer the rules give to the creation token of a new
    /// worktree, with the agent's inputs. `None` when the machine's clock
    /// ended the epoch between the creation and the question: the answer
    /// is then `/` for a reason that is not creation's.
    fn first_answer(rig: &Rig, lifecycle: &Lifecycle, record: &Record) -> Option<Paths> {
        let volume = rig.volume();
        let binding = EpochBinding::now(&*rig.clock, lifecycle.attach_instance()).ok()?;
        let (mut seen, opened) =
            SeenFile::open(&volume.seen(record.id), record.id, binding, hr_common::Epoch(7))
                .unwrap();
        if opened != Opened::Continued {
            println!("the clock ended the epoch of {}: {opened:?}", record.id);
            return None;
        }
        assert_eq!(seen.epoch(), record.creation_epoch);
        // The walk stamp: the cookie, touched before the walk.
        let cookie =
            std::fs::OpenOptions::new().write(true).open(volume.cookie(record.id)).unwrap();
        cookie.set_modified(std::time::SystemTime::now()).unwrap();
        let meta = cookie.metadata().unwrap();
        let walk = u64::try_from(meta.ctime()).unwrap() * 1_000_000_000
            + u64::try_from(meta.ctime_nsec()).unwrap();
        let upper = DirUpper::new(&rig.upper(record.id), KernelXattrs::new(xattrs()));
        let token = Token::creation(record.id).encode();
        let mut inputs = Inputs {
            token: &token,
            state: TrackState {
                caller: record.id,
                epoch: seen.epoch(),
                creation_epoch: record.creation_epoch,
                creation_stamp: record.creation_stamp,
                walk_stamp: Stamp::from_ctime_ns(walk),
            },
            binding: seen.binding(),
            upper: &upper,
            base: &DirBase(rig.lower.clone()),
            seen: &mut seen,
            unvouched: &UnvouchedNames::new(&rig.config.repo.unvouched_roots),
            verdicts: &UnvouchedCache::new(),
            external_inputs: 0,
            options: RuleOptions::default(),
        };
        match rules::answer(&mut inputs).unwrap() {
            Outcome::Answer(answer, _) => Some(answer.paths),
            Outcome::NeedVerdicts(roots) => panic!("verdicts wanted for {roots:?}"),
        }
    }

    #[test]
    fn the_first_answer_after_create_is_empty_on_ext4() {
        let Some(rig) = Rig::new("stamp") else { return };
        KernelXattrs::new(xattrs()).check_readable().unwrap();
        let lifecycle = rig.lifecycle();
        let creates = knob("HR_WORKTREE_CREATES", 1_000);
        let (mut empty, mut everything, mut listed, mut epochs_ended) = (0, 0, 0, 0);
        let mut runs = Vec::new();
        for _ in 0..creates {
            let created = lifecycle.create(&rig.spec()).unwrap();
            // What a first `git status` would do before it asks: look at
            // the root and at the `.git` file.
            let slot = rig.slot_path(created.record.slot.unwrap().number());
            std::fs::symlink_metadata(slot.join(".git")).unwrap();
            match first_answer(&rig, &lifecycle, &created.record) {
                Some(Paths::Listed(paths)) if paths.is_empty() => empty += 1,
                Some(Paths::Listed(_)) => listed += 1,
                Some(Paths::Everything) => everything += 1,
                None => epochs_ended += 1,
            }
            runs.push(created.steps);
            let removal = lifecycle.remove(created.record.id, true).unwrap();
            assert_eq!(reap_to_the_end(&lifecycle, &removal.reap.unwrap()), Reaped::Deleted);
        }
        let waits = rig.counters.get(Counter::CreateStampWaits);
        println!(
            "RESULT create.first_answer creates={creates} empty={empty} slash={everything} paths={listed} \
             epochs_ended_by_the_clock={epochs_ended} create.stamp_waits={waits} kernel={} load={}",
            std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap().trim(),
            load_average()
        );
        println!(
            "RESULT create.steps.small_fixture_us median upper={:.0} gitdir={:.0} index={:.0} mount={:.0} reply={:.0}",
            median_us(&runs, "upper"),
            median_us(&runs, "gitdir"),
            median_us(&runs, "index"),
            median_us(&runs, "mount"),
            median_us(&runs, "reply"),
        );
        assert_eq!((everything, listed), (0, 0), "a first answer was not empty");
        assert_eq!(empty + epochs_ended, creates);
        assert!(epochs_ended * 20 <= creates, "the clock ended {epochs_ended} of {creates} epochs");
        rig.finish(&lifecycle);
    }

    #[test]
    fn a_forced_removal_under_dirty_data_is_answered_before_the_sync() {
        let Some(rig) = Rig::new("dirty") else { return };
        let lifecycle = rig.lifecycle();
        let megabytes = knob("HR_WORKTREE_DIRTY_MIB", 512);
        let mut replies = Vec::new();
        let mut reaps = Vec::new();
        for _ in 0..knob("HR_WORKTREE_DIRTY_ROUNDS", 3) {
            let id = lifecycle.create(&rig.spec()).unwrap().record.id;
            let slot = rig.slot_path(0);
            // Written through the mount by another process, as a user's
            // work is, and not synced.
            let written = Command::new("dd")
                .args(["if=/dev/zero", "bs=1M", "status=none"])
                .arg(format!("count={megabytes}"))
                .arg(format!("of={}", slot.join("dirty.bin").display()))
                .status()
                .unwrap();
            assert!(written.success());
            let started = Instant::now();
            let removal = lifecycle.remove(id, true).unwrap();
            replies.push(started.elapsed());
            if removal.condemned {
                who_is_inside(&slot);
            }
            assert!(!removal.condemned);
            assert!(rig.mount_line(&slot).is_none());
            // Nothing is deleted yet: the bytes are in the upper.
            assert_eq!(
                std::fs::metadata(rig.upper(id).join("dirty.bin")).unwrap().len(),
                megabytes << 20
            );
            let started = Instant::now();
            assert_eq!(reap_to_the_end(&lifecycle, &removal.reap.unwrap()), Reaped::Deleted);
            reaps.push(started.elapsed());
            assert!(!rig.volume().worktree(id).exists());
        }
        replies.sort();
        reaps.sort();
        let ms = |time: &Duration| time.as_secs_f64() * 1e3;
        println!(
            "RESULT remove.force.dirty mib={megabytes} reply_ms min={:.3} median={:.3} max={:.3} \
             reap_ms median={:.1} load={}",
            ms(&replies[0]),
            ms(&replies[replies.len() / 2]),
            ms(&replies[replies.len() - 1]),
            ms(&reaps[reaps.len() / 2]),
            load_average()
        );
        rig.finish(&lifecycle);
    }

    /// A child process inside a worktree, in a mount namespace with a
    /// private copy of the mount table. For each line `git` it runs
    /// stock `git status` there as the worktree's owner and answers with
    /// one line, `exit <code> <output>`; for `write` it writes
    /// `late.txt` and answers `written`; anything else ends it.
    struct GitElsewhere {
        child: std::process::Child,
        stdin: std::process::ChildStdin,
        stdout: std::io::BufReader<std::process::ChildStdout>,
    }

    impl GitElsewhere {
        fn inside(slot: &Path) -> GitElsewhere {
            // In a user namespace of one identity this process is the
            // owner: there is no other user to become, and the kernel
            // denies `setgroups` there, so git runs as the caller.
            let as_owner = if Namespace::detect().one_identity() {
                String::new()
            } else {
                format!("setpriv --reuid {} --regid {} --clear-groups ", VIEW.uid, VIEW.gid)
            };
            let script = format!(
                "cd \"$0\" && echo ready && while read line; do case \"$line\" in \
                 git) out=$(HOME=/nonexistent GIT_CONFIG_NOSYSTEM=1 {as_owner}\
                 git -c core.fsmonitor=false status --porcelain 2>&1); \
                 echo \"exit $? $out\" | tr '\\n' ' '; echo ;; \
                 write) echo late > late.txt && sync late.txt && echo written ;; \
                 *) exit 0 ;; esac; done"
            );
            let mut child = Command::new("unshare")
                .args(["--mount", "--propagation", "private", "sh", "-c", &script])
                .arg(slot)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let stdin = child.stdin.take().unwrap();
            let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
            let mut elsewhere = GitElsewhere { child, stdin, stdout };
            assert_eq!(elsewhere.line(), "ready");
            elsewhere
        }

        fn line(&mut self) -> String {
            let mut line = String::new();
            std::io::BufRead::read_line(&mut self.stdout, &mut line).unwrap();
            line.trim_end().to_owned()
        }

        fn ask(&mut self, what: &str) -> String {
            self.stdin.write_all(format!("{what}\n").as_bytes()).unwrap();
            self.line()
        }

        fn leave(mut self) {
            self.stdin.write_all(b"bye\n").unwrap();
            assert!(self.child.wait().unwrap().success());
        }
    }

    /// A removal that was answered is not a worktree that is gone: the
    /// reap can still keep it, condemned (an overlay of its upper lives
    /// in a mount namespace out of the agent's sight) or parked (work
    /// arrived after the guard). Until the reap has deleted it, git's
    /// own state of the worktree stays where git put it: stock git works
    /// in the overlay that is still alive, and the branch stays in use,
    /// for the next creation and for stock git. So no branch is ever
    /// checked out in two worktrees (INV-STD-LAYOUT, ADR 0017), and
    /// nothing but stock git moves the git state of a worktree in use
    /// (ADR 0018).
    #[test]
    fn a_removed_worktree_keeps_its_gitdir_and_its_branch_until_the_reap_deletes_it() {
        let Some(rig) = Rig::new("branch-kept") else { return };
        let lifecycle = rig.lifecycle();
        let common = rig.volume().common_dir();
        let branched = || CreateSpec { branch: Some("feature".to_owned()), ..rig.spec() };
        let holders = || {
            let output = rig.git.output(&common, &["worktree", "list", "--porcelain"], &[]);
            assert!(output.success(), "{output:?}");
            let listing = String::from_utf8(output.stdout).unwrap();
            listing.lines().filter(|line| *line == "branch refs/heads/feature").count()
        };
        // What the branch of a removed worktree that is not deleted yet
        // must be: held by one worktree, refused to the next creation
        // and to stock `git branch -D`.
        let still_held = |when: &str| {
            assert_eq!(holders(), 1, "{when}");
            let refused = lifecycle.create(&branched()).unwrap_err();
            assert_eq!(refused.code(), "worktree.branch_in_use", "{when}");
            let deleted = rig.git.output(&common, &["branch", "-D", "feature"], &[]);
            assert!(!deleted.success(), "{when}: stock git deleted a branch in use: {deleted:?}");
            assert_eq!(holders(), 1, "{when}");
        };

        // Kept as condemned, after an unforced and after a forced removal.
        for forced in [false, true] {
            let when = |what: &str| format!("forced {forced}, {what}");
            let first = lifecycle.create(&branched()).unwrap().record;
            rig.mark_pushed();
            let mut elsewhere = GitElsewhere::inside(&rig.slot_path(0));
            assert_eq!(elsewhere.ask("git"), "exit 0", "{}", when("before the removal"));
            let removal = lifecycle.remove(first.id, forced).unwrap();
            assert!(!removal.condemned);
            // Answered and not reaped: the overlay lives on in the other
            // namespace, and git in it is whole.
            assert!(rig.gitdir(first.id).join("HEAD").is_file());
            assert_eq!(elsewhere.ask("git"), "exit 0", "{}", when("after the answer"));
            still_held(&when("after the answer"));
            assert_eq!(lifecycle.reap(&removal.reap.unwrap()).unwrap(), Reaped::Condemned);
            assert_eq!(elsewhere.ask("git"), "exit 0", "{}", when("after the reap"));
            still_held(&when("condemned"));
            // Its user leaves, the worktree is deleted, and only now is
            // the branch free.
            elsewhere.leave();
            let mut deleted = 0;
            for _ in 0..1_000 {
                deleted = lifecycle.delete_condemned().unwrap();
                if deleted != 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(deleted, 1, "{}", when("the condemned worktree stayed"));
            assert_eq!(holders(), 0, "{}", when("deleted"));
        }

        // Kept as parked: work that arrives through a private copy of
        // the mount table after the answer. The worktree comes back by
        // id, on its branch, and it is the only one there.
        let first = lifecycle.create(&branched()).unwrap().record;
        rig.mark_pushed();
        let mut elsewhere = GitElsewhere::inside(&rig.slot_path(0));
        let removal = lifecycle.remove(first.id, false).unwrap();
        assert_eq!(elsewhere.ask("write"), "written");
        elsewhere.leave();
        still_held("parked, after the answer");
        assert_eq!(lifecycle.reap(&removal.reap.unwrap()).unwrap(), Reaped::Parked);
        still_held("parked");
        let outcomes = attach(&lifecycle, Some(first.id));
        let [Attached::Mounted(back)] = &outcomes[..] else { panic!("{outcomes:?}") };
        let slot = rig.slot_path(back.slot.unwrap().number());
        assert_eq!(rig.git.text(&slot, &gitdir::SYMBOLIC_HEAD), "feature");
        assert_eq!(rig.status(&slot, false).0, "? late.txt\n");
        still_held("attached again");
        println!(
            "RESULT remove.branch_kept condemned=held parked=held deleted=free holders_max=1 load={}",
            load_average()
        );
        rig.finish(&lifecycle);
    }

    /// A child process inside a worktree in a mount namespace of its
    /// own. Its stdin held open keeps it alive.
    fn inside_another_namespace(slot: &Path, propagation: &str) -> std::process::Child {
        let mut child = Command::new("unshare")
            .args(["--mount", "--propagation", propagation, "sh", "-c"])
            .arg("cd \"$0\" && echo ready && read line && echo late > late.txt")
            .arg(slot)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0u8; 6];
        std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut ready).unwrap();
        assert_eq!(&ready, b"ready\n");
        child
    }

    #[test]
    fn a_process_in_a_namespace_the_mount_propagated_into_refuses_the_removal() {
        let Some(rig) = Rig::new("namespace") else { return };
        let lifecycle = rig.lifecycle();
        let id = lifecycle.create(&rig.spec()).unwrap().record.id;
        rig.mark_pushed();
        let slot = rig.slot_path(0);

        // As a pod gets its mounts: by propagation from the host.
        let mut child = inside_another_namespace(&slot, "slave");
        let refused = lifecycle.remove(id, false).unwrap_err();
        assert_eq!(refused.code(), "worktree.busy");
        assert_eq!(rig.record(id).state, WorktreeState::Live);
        assert!(rig.mount_line(&slot).is_some());
        assert!(rig.mount_line(&rig.config.run_layout().hold(id)).is_none());
        // It writes and leaves: the file is there, and the guard now
        // refuses on it.
        child.stdin.take().unwrap().write_all(b"go\n").unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(std::fs::read(slot.join("late.txt")).unwrap(), b"late\n");
        assert_eq!(lifecycle.remove(id, false).unwrap_err().code(), "worktree.work_exists");
        rig.finish(&lifecycle);
    }

    /// The busy test of the unmount sees a mount in use here and in every
    /// namespace the mount propagated into (a pod). It does not see a
    /// private copy of the mount table that a process made for itself.
    /// The reaper does: it asks the kernel whether the upper is still in
    /// use, and deletes nothing.
    #[test]
    fn a_private_copy_of_the_mount_table_condemns_instead_of_deleting() {
        let Some(rig) = Rig::new("private") else { return };
        let lifecycle = rig.lifecycle();
        let id = lifecycle.create(&rig.spec()).unwrap().record.id;
        rig.mark_pushed();
        let slot = rig.slot_path(0);
        let upper = rig.upper(id);
        // The question itself, while the overlay is mounted and after.
        let (scratch, elsewhere) = (rig.data.join("probe"), rig.mounts.join("elsewhere"));
        assert!(KernelMounter.upper_in_use(&upper, &scratch, &elsewhere).unwrap());
        // Asked with a work directory on the upper's own mount, the
        // question cannot be told from an overlay that works: an error.
        let same_mount = KernelMounter.upper_in_use(&rig.lower, &scratch, &rig.data.join("same"));
        assert_eq!(same_mount.unwrap_err().code(), "mount.option");

        let mut child = inside_another_namespace(&slot, "private");
        // The unmount here is not refused: the copy is out of its sight.
        let removal = lifecycle.remove(id, false).unwrap();
        assert!(rig.mount_line(&slot).is_none());
        assert_eq!(lifecycle.reap(&removal.reap.unwrap()).unwrap(), Reaped::Condemned);
        assert_eq!(rig.record(id).state, WorktreeState::Condemned);
        assert!(rig.mount_line(&rig.config.run_layout().hold(id)).is_none());
        assert!(KernelMounter.upper_in_use(&upper, &scratch, &elsewhere).unwrap());
        assert_eq!(lifecycle.delete_condemned().unwrap(), 0);
        // The process writes through its overlay, and the write is kept.
        child.stdin.take().unwrap().write_all(b"go\n").unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(std::fs::read(upper.join("late.txt")).unwrap(), b"late\n");
        // With the process gone its namespace is gone, and the overlay.
        let mut alive = true;
        for _ in 0..200 {
            alive = KernelMounter.upper_in_use(&upper, &scratch, &elsewhere).unwrap();
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!alive, "the overlay outlived its last namespace");
        // The question leaves the upper as it was, and now the worktree
        // can go.
        assert_eq!(std::fs::read(upper.join("late.txt")).unwrap(), b"late\n");
        assert_eq!(lifecycle.delete_condemned().unwrap(), 1);
        assert!(!rig.volume().worktree(id).exists());
        println!(
            "RESULT remove.private_namespace reaped=condemned late_write=kept deleted_after_exit=true"
        );
        rig.finish(&lifecycle);
    }

    #[test]
    fn origin_attributes_are_stripped_while_unmounted_and_the_inode_stays() {
        let Some(rig) = Rig::new("origin") else { return };
        let lifecycle = rig.lifecycle();
        let record = lifecycle.create(&rig.spec()).unwrap().record;
        let id = record.id;
        let slot = rig.slot_path(0);
        let upper = rig.upper(id);
        let overlay = OverlaySpec {
            target: slot.clone(),
            lower: rig.config.run_layout().snapshot(&record.snapshot()),
            upper: upper.clone(),
            work: rig.volume().work(id),
            tier: tier(),
        };
        // A write in place, by another process, copies the file up.
        let edit = |path: &str| {
            let done = Command::new("sh")
                .args(["-c", "echo edited >> \"$0\""])
                .arg(slot.join(path))
                .status()
                .unwrap();
            assert!(done.success());
        };
        edit("src/main.rs");
        assert!(has_origin(&upper.join("src/main.rs")), "the kernel stored no origin handle");
        let mounted_ino = std::fs::metadata(slot.join("src/main.rs")).unwrap().ino();

        // The mounter alone: with a stamp it looks only into directories
        // that changed since.
        KernelMounter.unmount(&slot).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let cookie = rig.volume().cookie(id);
        std::fs::write(&cookie, b"").unwrap();
        let stamp = Stamp::from_ctime_ns(
            u64::try_from(std::fs::metadata(&cookie).unwrap().ctime()).unwrap() * 1_000_000_000
                + u64::try_from(std::fs::metadata(&cookie).unwrap().ctime_nsec()).unwrap(),
        );
        std::thread::sleep(Duration::from_millis(5));
        KernelMounter.mount_overlay(&overlay).unwrap();
        edit("docs/guide.md");
        KernelMounter.unmount(&slot).unwrap();
        assert!(has_origin(&upper.join("docs/guide.md")));
        assert_eq!(KernelMounter.strip_origin(&upper, tier(), Some(stamp)).unwrap(), 1);
        assert!(
            !has_origin(&upper.join("docs/guide.md")) && has_origin(&upper.join("src/main.rs"))
        );
        assert_eq!(KernelMounter.strip_origin(&upper, tier(), None).unwrap(), 1);
        assert!(!has_origin(&upper.join("src/main.rs")));
        assert_eq!(KernelMounter.strip_origin(&upper, tier(), None).unwrap(), 0);

        // Through attach: what was copied up since the last attach is
        // stripped, and from then on the file has the upper's own inode
        // number, mount after mount (INV-INODE-STABLE).
        let outcomes = attach(&lifecycle, None);
        assert!(matches!(&outcomes[..], [Attached::Mounted(_)]), "{outcomes:?}");
        edit("bin/run");
        let before_strip = std::fs::metadata(slot.join("bin/run")).unwrap().ino();
        assert_eq!(lifecycle.detach().unwrap().unmounted, 1);
        assert!(has_origin(&upper.join("bin/run")));
        assert!(matches!(&attach(&lifecycle, None)[..], [Attached::Mounted(_)]));
        assert!(!has_origin(&upper.join("bin/run")));
        let own = |path: &str| std::fs::metadata(upper.join(path)).unwrap().ino();
        let seen = |path: &str| std::fs::metadata(slot.join(path)).unwrap().ino();
        for path in ["bin/run", "src/main.rs", "docs/guide.md"] {
            assert_eq!(seen(path), own(path), "{path}");
        }
        assert_eq!(lifecycle.detach().unwrap().unmounted, 1);
        assert!(matches!(&attach(&lifecycle, None)[..], [Attached::Mounted(_)]));
        for path in ["bin/run", "src/main.rs", "docs/guide.md"] {
            assert_eq!(seen(path), own(path), "{path} after another attach");
        }
        println!(
            "RESULT origin.inode in_place_copy_up: with_origin={mounted_ino} and {before_strip}, \
             after_strip={} (the upper's own, stable from the first attach on)",
            seen("bin/run")
        );
        assert_eq!(std::fs::read(slot.join("bin/run")).unwrap(), b"#!/bin/sh\necho run\nedited\n");
        rig.finish(&lifecycle);
    }

    /// The rootless tier has one owner, the process's own. A view of
    /// any other is refused with a kind a caller can act on, before a
    /// slot, an id or a file is made; so is a volume whose repository
    /// is configured for an owner that does not exist here.
    #[test]
    fn a_view_of_another_owner_is_refused_before_anything_is_made() {
        if let Some(why) = hr_testkit::privilege::skip_unless_one_identity(
            "a lifecycle whose worktrees have one owner",
        ) {
            println!("{why}");
            return;
        }
        let Some(rig) = Rig::new("owner") else { return };
        let lifecycle = rig.lifecycle();
        lifecycle.load().unwrap();
        for (uid, gid) in [WANTED, (VIEW.uid, 1001), (65534, 65534)] {
            let view = View { uid, gid, ..*VIEW };
            let spec =
                CreateSpec { snapshot: SnapshotId { view, commit: rig.repo.commit }, ..rig.spec() };
            let refused = lifecycle.create(&spec).unwrap_err();
            assert_eq!(
                (refused.kind(), refused.code()),
                (hr_common::ErrorKind::Unsupported, "worktree.owner_unmapped"),
                "{uid}:{gid}: {refused}"
            );
            assert_eq!(lifecycle.check_owner(uid, gid).unwrap_err().code(), refused.code());
        }
        assert!(lifecycle.list().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(rig.volume().worktrees()).unwrap().count(), 0);
        assert!(rig.mount_line(&rig.slot_path(0)).is_none());
        // The one owner is accepted, and nothing is given away to it:
        // every file of the worktree already is its own.
        lifecycle.check_owner(VIEW.uid, VIEW.gid).unwrap();
        let record = lifecycle.create(&rig.spec()).unwrap().record;
        let upper = std::fs::metadata(rig.upper(record.id)).unwrap();
        assert_eq!((upper.uid(), upper.gid()), (VIEW.uid, VIEW.gid));

        // A repository configured for another owner: the volume does not
        // load, and its common dir is not made for an owner nobody is.
        let mut config = rig.config.clone();
        config.volume.path = rig.data.join("other-volume");
        (config.repo.owner_uid, config.repo.owner_gid) = WANTED;
        let other = Lifecycle::new(Deps {
            config: config.clone(),
            mounter: Arc::new(KernelMounter),
            git: rig.git.clone(),
            trees: rig.trees.clone(),
            clock: rig.clock.clone(),
            counters: rig.counters.clone(),
            events: rig.events.clone(),
        });
        let refused = other.load().unwrap_err();
        assert_eq!(refused.code(), "worktree.owner_unmapped", "{refused}");
        assert!(!hr_common::VolumeLayout::of_volume(&config.volume.path).common_dir().exists());
        rig.finish(&lifecycle);
    }

    /// Every entry below `root` with what a touch would change: type,
    /// mode, owner, size, both times, inode number and, for a file, its
    /// content. A whiteout is a device and is not opened.
    fn fingerprint(root: &Path) -> Vec<(PathBuf, String)> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(Result::unwrap).collect();
            entries.sort_by_key(std::fs::DirEntry::file_name);
            for entry in entries {
                let path = entry.path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let content = if meta.is_file() {
                    format!("{:?}", std::fs::read(&path).unwrap())
                } else if meta.file_type().is_symlink() {
                    std::fs::read_link(&path).unwrap().display().to_string()
                } else {
                    String::new()
                };
                out.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    format!(
                        "{:o} {}:{} size {} mtime {}.{} ctime {}.{} ino {} rdev {} {content}",
                        meta.mode(),
                        meta.uid(),
                        meta.gid(),
                        meta.size(),
                        meta.mtime(),
                        meta.mtime_nsec(),
                        meta.ctime(),
                        meta.ctime_nsec(),
                        meta.ino(),
                        meta.rdev(),
                    ),
                ));
                if meta.is_dir() {
                    walk(root, &path, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out
    }

    /// A record of an owner that does not exist in this user namespace
    /// (a volume made outside the namespace, or on another node) is
    /// refused by attach in its reply. Nothing is mounted and nothing
    /// of the worktree is touched: not its record, not its upper, also
    /// when the record is in state `creating`, which attach otherwise
    /// repairs or undoes. So no fork ever reaches such an upper.
    #[test]
    fn attach_refuses_a_record_of_an_owner_that_does_not_exist_here() {
        if let Some(why) = hr_testkit::privilege::skip_unless_one_identity(
            "a lifecycle whose worktrees have one owner",
        ) {
            println!("{why}");
            return;
        }
        let Some(rig) = Rig::new("attach-owner") else { return };
        let lifecycle = rig.lifecycle();
        let id = lifecycle.create(&rig.spec()).unwrap().record.id;
        let slot = rig.slot_path(0);
        make_work(&slot);
        let work = listing(&slot);
        assert_eq!(lifecycle.detach().unwrap().unmounted, 1);
        let record_file = rig.volume().record(id);
        let own = rig.record(id);

        for state in [WorktreeState::Live, WorktreeState::Creating] {
            // The record as a node where owner 1000:1000 exists wrote it.
            let mut foreign = own.clone();
            foreign.view = View { uid: WANTED.0, gid: WANTED.1, ..own.view };
            foreign.state = state;
            hr_common::durable::write_atomic(
                &record_file,
                &foreign.encode(),
                hr_common::durable::Durability::None,
            )
            .unwrap();
            let before = fingerprint(&rig.volume().worktree(id));
            assert!(before.iter().any(|(path, _)| path.ends_with("upper/new.txt")), "{before:?}");

            // A new process over the volume: load, then attach.
            let restarted = rig.lifecycle();
            restarted.load().unwrap();
            let outcomes = attach(&restarted, None);
            let [Attached::Refused(refused, why)] = &outcomes[..] else {
                panic!("{state:?}: {outcomes:?}")
            };
            assert_eq!(*refused, id);
            assert!(why.starts_with("worktree.owner_unmapped: "), "{state:?}: {why}");
            assert!(why.contains("1000:1000"), "{why}");
            // By its id the same, and a fork of it is refused too.
            let by_id = attach(&restarted, Some(id));
            assert!(matches!(&by_id[..], [Attached::Refused(..)]), "{by_id:?}");
            assert!(restarted.fork(id, None, Some("copy"), None).is_err());
            assert!(rig.mount_line(&slot).is_none(), "{state:?}: mounted");
            assert_eq!(restarted.list().unwrap().len(), 1);
            assert_eq!(rig.record(id), foreign);
            let after = fingerprint(&rig.volume().worktree(id));
            assert_eq!(after, before, "{state:?}: the worktree was touched");
        }

        // The record of the one owner again: it mounts, with its work.
        hr_common::durable::write_atomic(
            &record_file,
            &own.encode(),
            hr_common::durable::Durability::None,
        )
        .unwrap();
        let restarted = rig.lifecycle();
        restarted.load().unwrap();
        let outcomes = attach(&restarted, None);
        assert!(matches!(&outcomes[..], [Attached::Mounted(_)]), "{outcomes:?}");
        assert_eq!(listing(&slot), work);
        rig.finish(&restarted);
    }

    /// The question the agent asks before it hands a worktree of the
    /// rootless tier to a caller: whether a process sees, at a path,
    /// the mount this process sees there. Against the kernel: this
    /// process and one in a namespace the mount propagated into do; one
    /// that holds a private copy of the mount table without the mount
    /// does not, nor does a process that is gone. And the creation that
    /// asks it about the new worktree's own slot: refused and taken
    /// back for a private copy from before the creation. (A process outside
    /// the user namespace of the rootless tier cannot be made from
    /// inside it: external-caller rootless tests verify that case.)
    #[test]
    fn a_process_that_does_not_see_a_mount_is_told_from_one_that_does() {
        let Some(rig) = Rig::new("sight") else { return };
        let lifecycle = rig.lifecycle();
        lifecycle.create(&rig.spec()).unwrap();
        let slot = rig.slot_path(0);
        assert!(rig.mount_line(&slot).is_some());
        let sees = |pid: u32| KernelMounter.seen_by(&slot, pid).unwrap();

        assert!(sees(std::process::id()));
        // A fork of the mount namespace that receives its mounts.
        let mut inside = inside_another_namespace(&slot, "slave");
        assert!(sees(inside.id()));
        // A private copy in which the worktree is not mounted: the path
        // is the bare slot directory there.
        let mut blind = Command::new("unshare")
            .args(["--mount", "--propagation", "private", "sh", "-c"])
            .arg("umount \"$0\" && echo ready && read line")
            .arg(&slot)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0u8; 6];
        std::io::Read::read_exact(blind.stdout.as_mut().unwrap(), &mut ready).unwrap();
        assert_eq!(&ready, b"ready\n");
        assert!(rig.mount_line(&slot).is_some(), "the unmount in the copy reached this namespace");
        assert!(!sees(blind.id()));
        // The same question about a directory that is no mount: both
        // processes see the same directory. And about a path where this
        // process sees nothing: so does the other.
        assert!(KernelMounter.seen_by(&rig.config.node.slot_root, blind.id()).unwrap());
        let absent = rig.mounts.join("never-made");
        assert!(KernelMounter.seen_by(&absent, blind.id()).unwrap());

        // A worktree made for a process must be seen by it
        // (`Lifecycle::create_for`). A private copy of the mount table
        // (`unshare --mount`, whose default propagation is private)
        // taken before the worktree exists never gets its overlay: the
        // slot is the bare directory there, and the creation is taken
        // back whole. A process the mount propagates to is served.
        let mut copied = Command::new("unshare")
            .args(["--mount", "sh", "-c", "echo ready && read line"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Read::read_exact(copied.stdout.as_mut().unwrap(), &mut ready).unwrap();
        assert_eq!(&ready, b"ready\n");
        // What was mounted before the copy is in it.
        assert!(sees(copied.id()));
        let second = rig.slot_path(1);
        let refused = lifecycle.create_for(&rig.spec(), copied.id()).unwrap_err();
        assert_eq!(refused.code(), "worktree.unseen", "{refused}");
        assert!(refused.to_string().contains(&second.display().to_string()), "{refused}");
        assert!(rig.mount_line(&second).is_none(), "the refused worktree is still mounted");
        assert_eq!(lifecycle.list().unwrap().len(), 1);
        assert_eq!(std::fs::read_dir(rig.volume().worktrees()).unwrap().count(), 1);
        let served = lifecycle.create_for(&rig.spec(), inside.id()).unwrap().record;
        assert_eq!(rig.slot_path(1), second);
        assert!(rig.mount_line(&second).is_some());
        assert!(KernelMounter.seen_by(&second, inside.id()).unwrap());
        // The copy still does not have it, and a fork for that process
        // is taken back the same way.
        assert!(!KernelMounter.seen_by(&second, copied.id()).unwrap());
        let forked = lifecycle.fork_for(served.id, None, None, None, copied.id()).unwrap_err();
        assert_eq!(forked.code(), "worktree.unseen", "{forked}");
        assert!(rig.mount_line(&rig.slot_path(2)).is_none());
        assert_eq!(lifecycle.list().unwrap().len(), 2);
        assert_eq!(std::fs::read_dir(rig.volume().worktrees()).unwrap().count(), 2);
        copied.stdin.take().unwrap().write_all(b"go\n").unwrap();
        assert!(copied.wait().unwrap().success());

        let gone = blind.id();
        blind.stdin.take().unwrap().write_all(b"go\n").unwrap();
        assert!(blind.wait().unwrap().success());
        assert!(!sees(gone), "a process that is gone sees nothing");
        assert!(!sees(0));
        assert!(!KernelMounter.seen_by(&absent, gone).unwrap());
        inside.stdin.take().unwrap().write_all(b"go\n").unwrap();
        assert!(inside.wait().unwrap().success());
        println!(
            "RESULT mount.seen_by own=true propagated=true private_copy_without=false gone=false \
             private_copy_from_before_a_creation: create_for=worktree.unseen \
             fork_for=worktree.unseen left=nothing"
        );
        rig.finish(&lifecycle);
    }

    /// The rootless tier's options, mounted by real root: the rig blocks
    /// the user namespace the tier lives in, and the options are the
    /// kernel's to accept or refuse either way.
    #[test]
    fn the_rootless_options_mount_and_refuse_a_base_directory_rename() {
        let Some(rig) = Rig::new("rootless") else { return };
        let lifecycle = rig.lifecycle();
        let spec = CreateSpec { tier: Tier::Rootless, ..rig.spec() };
        let record = lifecycle.create(&spec).unwrap().record;
        assert_eq!(rig.record(record.id).tier, Tier::Rootless);
        let slot = rig.slot_path(0);
        let line = rig.mount_line(&slot).unwrap();
        println!("mountinfo: {line}");
        let superblock = line.split_once(" - ").unwrap().1;
        assert!(superblock.contains(",userxattr"), "{line}");
        assert!(
            !superblock.contains("redirect_dir=on") && !superblock.contains("volatile"),
            "{line}"
        );
        // Without redirects a directory of the snapshot cannot be
        // renamed; files and new directories can.
        let renamed = std::fs::rename(slot.join("docs"), slot.join("papers")).unwrap_err();
        assert_eq!(renamed.raw_os_error(), Some(libc::EXDEV));
        std::fs::rename(slot.join("README.md"), slot.join("READ.md")).unwrap();
        std::fs::remove_dir_all(slot.join("bin")).unwrap();
        std::fs::create_dir(slot.join("bin")).unwrap();
        std::fs::write(slot.join("bin/new"), "x").unwrap();
        // A fork carries the tier's attributes: the opaque directory
        // stays opaque.
        let upper = rig.upper(record.id);
        assert!(std::fs::read_dir(&upper).unwrap().count() > 3);
        let forked = lifecycle.fork(record.id, None, None, None).unwrap().record;
        assert_eq!(forked.tier, Tier::Rootless);
        assert_eq!(listing(&rig.slot_path(1)), listing(&slot));
        // Attach mounts a record in its own tier.
        assert_eq!(lifecycle.detach().unwrap().unmounted, 2);
        let outcomes = attach(&lifecycle, None);
        assert_eq!(
            outcomes.iter().filter(|outcome| matches!(outcome, Attached::Mounted(_))).count(),
            2
        );
        assert!(rig.mount_line(&slot).unwrap().contains(",userxattr"));
        assert_eq!(listing(&rig.slot_path(1)), listing(&slot));
        rig.finish(&lifecycle);
    }

    /// Every path below a directory with what it is: for comparing two
    /// worktrees.
    fn listing(root: &Path) -> Vec<(PathBuf, String)> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(Result::unwrap).collect();
            entries.sort_by_key(std::fs::DirEntry::file_name);
            for entry in entries {
                let path = entry.path();
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                if relative == Path::new(".git") {
                    continue;
                }
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let what = if meta.is_dir() {
                    walk(root, &path, out);
                    "directory".to_owned()
                } else if meta.file_type().is_symlink() {
                    format!("link to {}", std::fs::read_link(&path).unwrap().display())
                } else {
                    format!("{:o} {:?}", meta.mode() & 0o777, std::fs::read(&path).unwrap())
                };
                out.push((relative, what));
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out
    }

    /// Edits of every kind the overlay records differently, made as the
    /// worktree's owner.
    fn make_work(slot: &Path) {
        let script = "set -e; cd \"$0\"; \
            echo edited >> README.md; \
            rm docs/guide.md; \
            echo new > new.txt; mkdir -p fresh/dir; echo deep > fresh/dir/file; \
            mv src/lib src/moved; \
            rm -r bin; mkdir bin; echo other > bin/other; \
            ln -sf docs link; \
            chmod +x src/main.rs; \
            echo ignored > debug.log";
        // In a user namespace of one identity this process is the owner,
        // and there is no other user to become.
        let status = if Namespace::detect().one_identity() {
            Command::new("sh").args(["-c", script]).arg(slot).status().unwrap()
        } else {
            Command::new("setpriv")
                .args(["--reuid", "1000", "--regid", "1000", "--clear-groups", "sh", "-c", script])
                .arg(slot)
                .status()
                .unwrap()
        };
        assert!(status.success());
    }

    #[test]
    fn a_fork_sees_what_its_source_saw_and_carries_no_origin() {
        let Some(rig) = Rig::new("fork") else { return };
        let lifecycle = rig.lifecycle();
        let source = lifecycle.create(&rig.spec()).unwrap().record;
        let slot = rig.slot_path(0);
        make_work(&slot);
        // The upper holds a whiteout, a redirected directory, an opaque
        // one and a copied-up file with its origin handle.
        let upper = rig.upper(source.id);
        assert!(hr_worktree::mount::is_whiteout(
            &std::fs::symlink_metadata(upper.join("docs/guide.md")).unwrap()
        ));
        assert!(has_origin(&upper.join("README.md")));

        let forked = lifecycle.fork(source.id, None, Some("copy"), None).unwrap().record;
        let fork_slot = rig.slot_path(1);
        assert_eq!(forked.slot, Slot::new(1));
        // The same tree, entry for entry and byte for byte.
        let (ours, theirs) = (listing(&slot), listing(&fork_slot));
        assert!(ours.len() >= 14, "{}", ours.len());
        assert_eq!(theirs, ours);
        // Stock git, looking at every file, says the same in both.
        let status = rig.status(&slot, false);
        assert!(status.0.lines().count() >= 6 && status.1.is_empty(), "{status:?}");
        assert_eq!(rig.status(&fork_slot, false), status);
        assert_eq!(rig.git.text(&fork_slot, &["rev-parse", "HEAD"]), rig.repo.commit.to_string());
        // No file of the copy carries an origin handle, and its index
        // has a token that is never current.
        let mut pending = vec![rig.upper(forked.id)];
        let mut checked = 0;
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().map(Result::unwrap) {
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                } else {
                    assert!(!has_origin(&entry.path()), "{}", entry.path().display());
                    checked += 1;
                }
            }
        }
        assert!(checked >= 7, "{checked}");
        let index = std::fs::read(gitdir::index_path(&rig.gitdir(forked.id))).unwrap();
        let token = Token::parse(Index::parse(&index).unwrap().fsmonitor().unwrap().token).unwrap();
        assert_eq!(token, Token::never_current(forked.id));
        // An edit in the fork stays in the fork.
        std::fs::write(fork_slot.join("only-in-fork"), "x").unwrap();
        assert!(!slot.join("only-in-fork").exists());
        // On a new branch, which no other worktree has.
        let branched = lifecycle.fork(source.id, Some("topic"), None, None).unwrap().record;
        let third = rig.slot_path(2);
        assert_eq!(rig.git.text(&third, &gitdir::SYMBOLIC_HEAD), "topic");
        assert_eq!(listing(&third), ours);
        let taken = lifecycle.fork(source.id, Some("topic"), None, None).unwrap_err();
        assert_eq!(taken.code(), "worktree.branch_in_use");
        assert_eq!(rig.record(branched.id).state, WorktreeState::Live);
        rig.finish(&lifecycle);
    }

    /// Stock git with one action run once, right after the guard's last
    /// question: a writer that enters between the probe and the unmount.
    struct Racing {
        git: Arc<Git>,
        after_guard: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl GitRunner for Racing {
        fn run(&self, call: &GitCall<'_>) -> Result<GitOutput, GitError> {
            let output = self.git.run(call);
            if call.args.contains(&"rev-list")
                && let Some(action) = self.after_guard.lock().unwrap().take()
            {
                action();
            }
            output
        }
    }

    #[test]
    fn a_writer_between_the_guard_and_the_unmount_keeps_its_file_or_refuses_the_removal() {
        let Some(rig) = Rig::new("race") else { return };
        let racing = Arc::new(Racing { git: rig.git.clone(), after_guard: Mutex::new(None) });
        let lifecycle = rig.lifecycle_with(racing.clone());

        // The writer writes, syncs and leaves: the removal is answered,
        // the reaper finds the late file and parks the worktree.
        let id = lifecycle.create(&rig.spec()).unwrap().record.id;
        rig.mark_pushed();
        let slot = rig.slot_path(0);
        let late = slot.join("late.txt");
        *racing.after_guard.lock().unwrap() = Some(Box::new(move || {
            let done = Command::new("sh")
                .args(["-c", "echo 'written after the guard' > \"$0\" && sync \"$0\""])
                .arg(&late)
                .status()
                .unwrap();
            assert!(done.success());
        }));
        let removal = lifecycle.remove(id, false).unwrap();
        assert!(rig.mount_line(&slot).is_none());
        assert_eq!(lifecycle.reap(&removal.reap.unwrap()).unwrap(), Reaped::Parked);
        assert_eq!(rig.record(id).state, WorktreeState::Parked);
        assert_eq!(
            std::fs::read(rig.upper(id).join("late.txt")).unwrap(),
            b"written after the guard\n"
        );
        assert!(rig.mount_line(&rig.config.run_layout().hold(id)).is_none());
        // It comes back by id with the file in it.
        let outcomes = attach(&lifecycle, Some(id));
        let [Attached::Mounted(back)] = &outcomes[..] else { panic!("{outcomes:?}") };
        let slot = rig.slot_path(back.slot.unwrap().number());
        assert_eq!(std::fs::read(slot.join("late.txt")).unwrap(), b"written after the guard\n");
        assert_eq!(rig.git.text(&slot, &["rev-parse", "--show-toplevel"]), text(&slot));
        assert_eq!(rig.status(&slot, false).0, "? late.txt\n");
        std::fs::remove_file(slot.join("late.txt")).unwrap();

        // The writer is still inside with a file open: the kernel
        // refuses the unmount, the removal is refused, nothing changed.
        let held: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
        let (keeper, path) = (held.clone(), slot.join("held.txt"));
        *racing.after_guard.lock().unwrap() = Some(Box::new(move || {
            let mut file = std::fs::File::create(&path).unwrap();
            file.write_all(b"first half, ").unwrap();
            *keeper.lock().unwrap() = Some(file);
        }));
        let refused = lifecycle.remove(id, false).unwrap_err();
        assert_eq!(refused.code(), "worktree.busy");
        assert_eq!(rig.record(id).state, WorktreeState::Live);
        assert!(rig.mount_line(&slot).is_some());
        assert!(rig.mount_line(&rig.config.run_layout().hold(id)).is_none());
        let mut file = held.lock().unwrap().take().unwrap();
        file.write_all(b"second half\n").unwrap();
        file.sync_all().unwrap();
        assert_eq!(std::fs::read(slot.join("held.txt")).unwrap(), b"first half, second half\n");

        // Forced while it is inside: detached lazily and condemned. Its
        // writes still reach the upper, and nothing is deleted in this
        // boot.
        let removal = lifecycle.remove(id, true).unwrap();
        assert!(removal.condemned && removal.reap.is_none());
        assert!(rig.mount_line(&slot).is_none());
        file.write_all(b"after the forced removal\n").unwrap();
        file.sync_all().unwrap();
        assert_eq!(rig.record(id).state, WorktreeState::Condemned);
        assert_eq!(lifecycle.delete_condemned().unwrap(), 0);
        assert_eq!(
            std::fs::read(rig.upper(id).join("held.txt")).unwrap(),
            b"first half, second half\nafter the forced removal\n"
        );
        // The writer leaves: the detached overlay dies with its last
        // user, and only then is the upper deleted.
        drop(file);
        let mut deleted = 0;
        for _ in 0..500 {
            deleted = lifecycle.delete_condemned().unwrap();
            if deleted != 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(deleted, 1);
        assert!(!rig.volume().worktree(id).exists());
        // A process whose working directory is inside refuses too.
        let second = lifecycle.create(&rig.spec()).unwrap().record;
        let slot = rig.slot_path(second.slot.unwrap().number());
        let mut sleeper = Command::new("sleep").arg("60").current_dir(&slot).spawn().unwrap();
        assert_eq!(lifecycle.remove(second.id, false).unwrap_err().code(), "worktree.busy");
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        let removal = lifecycle.remove(second.id, false).unwrap();
        assert_eq!(reap_to_the_end(&lifecycle, &removal.reap.unwrap()), Reaped::Deleted);
        println!(
            "RESULT remove.race late_writer=parked open_file=refused forced_busy=condemned cwd=refused"
        );
        rig.finish(&lifecycle);
    }

    /// Stock git as the worktree's owner, whatever the caller asked: an
    /// eject runs in the owner's own process.
    struct AsOwner(Arc<Git>);

    impl GitRunner for AsOwner {
        fn run(&self, call: &GitCall<'_>) -> Result<GitOutput, GitError> {
            // The one owner of a user namespace of one identity is the
            // caller itself.
            let run_as = (!Namespace::detect().one_identity()).then_some((VIEW.uid, VIEW.gid));
            self.0.run(&GitCall { run_as, ..call.clone() })
        }
    }

    #[test]
    fn salvage_and_eject_carry_the_work_out_of_a_real_overlay() {
        let Some(rig) = Rig::new("escape") else { return };
        let lifecycle = rig.lifecycle();
        let id = lifecycle.create(&rig.spec()).unwrap().record.id;
        let slot = rig.slot_path(0);
        make_work(&slot);

        // Eject: stock git makes a plain checkout with the same status.
        let out = rig.data.join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::os::unix::fs::chown(&out, Some(VIEW.uid), Some(VIEW.gid)).unwrap();
        let dest = out.join("ejected");
        let slot_root = &rig.config.node.slot_root;
        eject(&rig.volume(), slot_root, &AsOwner(rig.git.clone()), id, &dest).unwrap();
        // What an eject by the owner would own.
        let owner = format!("{}:{}", VIEW.uid, VIEW.gid);
        let chown = Command::new("chown").args(["-R", &owner]).arg(&dest).status().unwrap();
        assert!(chown.success());
        assert!(dest.join(".git").is_dir());
        let ignored = |worktree: &Path| {
            let args = [
                "-c",
                "core.fsmonitor=false",
                "status",
                "--porcelain=v2",
                "--ignored",
                "--untracked-files=all",
            ];
            let output = rig.git.output(worktree, &args, &[]);
            assert!(output.success() && output.stderr.is_empty(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let status = ignored(&slot);
        assert!(status.lines().count() >= 8, "{status}");
        assert_eq!(ignored(&dest), status);
        assert_eq!(listing(&dest), listing(&slot));

        // Salvage: no daemon, no mount, no git; the names the upper
        // deleted are listed.
        lifecycle.detach().unwrap();
        let salvaged = rig.data.join("salvaged");
        let copied = salvage(&rig.volume(), id, &salvaged).unwrap();
        assert!(copied >= 7, "{copied}");
        assert_eq!(std::fs::read(salvaged.join("README.md")).unwrap(), b"# fixture\nedited\n");
        assert_eq!(std::fs::read(salvaged.join("fresh/dir/file")).unwrap(), b"deep\n");
        assert_eq!(std::fs::read(salvaged.join("bin/other")).unwrap(), b"other\n");
        assert_eq!(std::fs::read_link(salvaged.join("link")).unwrap(), Path::new("docs"));
        let deleted = std::fs::read_to_string(salvaged.join(SALVAGE_DELETED)).unwrap();
        let mut deleted: Vec<&str> = deleted.lines().collect();
        deleted.sort_unstable();
        assert_eq!(deleted, ["docs/guide.md", "src/lib"]);
        println!("RESULT escape salvage_files={copied} whiteouts_listed={}", deleted.len());
        rig.finish(&lifecycle);
    }

    #[test]
    fn creation_steps_on_the_monorepo() {
        let (mono, plain) =
            (Path::new("/var/lib/hyperrepo/mono.git"), Path::new("/var/lib/hyperrepo/plain"));
        let found = Privileges::detect();
        if let Some(why) = skip_unless(
            found.linux && found.root && mono.is_dir() && plain.is_dir(),
            "Linux, root and the monorepo fixture of the VM",
        ) {
            println!("{why}");
            return;
        }
        // The fixture's files belong to the VM's user: that is the view.
        let meta = std::fs::metadata(plain).unwrap();
        let view = View { contract: 1, uid: meta.uid(), gid: meta.gid() };
        let unique = format!("mono-{}", std::process::id());
        let data = PathBuf::from(DATA).join(&unique);
        let mounts = PathBuf::from(format!("/tmp/hr-p6-worktree-{unique}"));
        cleanup(&mounts, &data);
        let before = MountTable::snapshot();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&mounts).unwrap();
        struct Clean(PathBuf, PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                cleanup(&self.0, &self.1);
            }
        }
        let _clean = Clean(mounts.clone(), data.clone());

        let git = Arc::new(Git::as_user(view.uid, view.gid));
        let repo = commit_of(&git, mono, "HEAD");
        let mut config = Config::default();
        config.node.state_dir = data.join("node");
        config.node.run_dir = mounts.join("run");
        config.node.slot_root = mounts.join("wt");
        config.node.bin_dir = data.join("bin");
        config.volume.path = data.join("volume");
        config.repo.owner_uid = view.uid;
        config.repo.owner_gid = view.gid;
        std::fs::create_dir_all(&config.node.state_dir).unwrap();
        // Read-only inputs, reached through links: the mirror and the
        // snapshot.
        std::os::unix::fs::symlink(mono, config.node_layout().mirror()).unwrap();
        let snapshot = SnapshotId { view, commit: repo.commit };
        let served = config.run_layout().snapshot(&snapshot);
        std::fs::create_dir_all(served.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(plain, &served).unwrap();
        quiet_hook(&config.node.bin_dir);

        let started = Instant::now();
        let trees = Arc::new(import_trees(&git, &repo, &config.node_layout().trees()));
        let import = started.elapsed();
        let snapshot_of_trees = trees.snapshot();

        // INV-INDEX-EQUIV, first half, at the size that matters.
        let mut native_ms = Vec::new();
        let mut plain_index = Vec::new();
        for _ in 0..5 {
            let started = Instant::now();
            plain_index = template::read_tree_index(&snapshot_of_trees, &repo.root_tree).unwrap();
            native_ms.push(started.elapsed().as_secs_f64() * 1e3);
        }
        native_ms.sort_by(f64::total_cmp);
        let scratch = data.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        std::os::unix::fs::chown(&scratch, Some(view.uid), Some(view.gid)).unwrap();
        let stock_file = scratch.join("stock.index");
        let stock = git.output(
            mono,
            &[
                "-c",
                "index.version=4",
                "-c",
                "index.skipHash=true",
                "read-tree",
                &repo.commit.to_string(),
            ],
            &[("GIT_INDEX_FILE", OsString::from(&stock_file))],
        );
        assert!(stock.success(), "{stock:?}");
        let entries = Index::parse(&plain_index).unwrap().entry_count();
        assert!(
            plain_index == std::fs::read(&stock_file).unwrap(),
            "the native index differs from git read-tree"
        );
        println!(
            "RESULT index.read_tree_equal entries={entries} bytes={} native_ms min={:.1} median={:.1} \
             tree_import_s={:.1} load={}",
            plain_index.len(),
            native_ms[0],
            native_ms[2],
            import.as_secs_f64(),
            load_average()
        );

        let counters = Arc::new(Counters::new());
        let lifecycle = Lifecycle::new(Deps {
            config: config.clone(),
            mounter: Arc::new(KernelMounter),
            git: git.clone(),
            trees: trees.clone(),
            clock: Arc::new(SystemClock::new()),
            counters: counters.clone(),
            events: Arc::new(MemorySink::default()),
        });
        let spec = CreateSpec {
            tier: tier(),
            snapshot,
            root_tree: repo.root_tree,
            branch: None,
            name: None,
            link: None,
        };
        let rounds = knob("HR_WORKTREE_MONO_CREATES", 30);
        let report = |what: &str, runs: &[Vec<Step>]| {
            let total: f64 = ["upper", "gitdir", "index", "mount", "reply"]
                .iter()
                .map(|name| median_us(runs, name))
                .sum();
            println!(
                "RESULT create.steps.{what} n={} median_us upper={:.0} gitdir={:.0} index={:.0} mount={:.0} \
                 reply={:.0} sum={:.0} load={}",
                runs.len(),
                median_us(runs, "upper"),
                median_us(runs, "gitdir"),
                median_us(runs, "index"),
                median_us(runs, "mount"),
                median_us(runs, "reply"),
                total,
                load_average()
            );
        };
        let create_many = |expect_template: bool| {
            let mut runs = Vec::new();
            for _ in 0..rounds {
                let created = lifecycle.create(&spec).unwrap();
                assert_eq!(created.template_hit, expect_template);
                runs.push(created.steps);
                let removal = lifecycle.remove(created.record.id, true).unwrap();
                assert_eq!(reap_to_the_end(&lifecycle, &removal.reap.unwrap()), Reaped::Deleted);
            }
            runs
        };

        // Without a template: the native writer is on the path.
        report("native_index", &create_many(false));

        // One worktree's first status adds the untracked cache: the
        // bake. Its index becomes the template.
        let baker = lifecycle.create(&spec).unwrap().record;
        let slot = Slot::new(0).unwrap().path(&config.node.slot_root);
        let listed = git.text(&slot, &["worktree", "list", "--porcelain"]);
        assert!(listed.contains(&format!("worktree {}", slot.display())), "{listed}");
        let volume = hr_common::VolumeLayout::of_volume(&config.volume.path);
        let index = gitdir::index_path(&volume.gitdir(baker.id));
        let started = Instant::now();
        let status = git.output(
            &slot,
            &["status", "--porcelain=v2"],
            &[("GIT_OPTIONAL_LOCKS", OsString::from("1"))],
        );
        let bake = started.elapsed();
        assert!(
            status.success() && status.stdout.is_empty() && status.stderr.is_empty(),
            "{status:?}"
        );
        let baked = std::fs::read(&index).unwrap();
        let key =
            TemplateKey { view, commit: repo.commit, env: lifecycle.template_env().unwrap().key() };
        let stored = lifecycle.templates().store(&key, &baked, Some(&slot)).unwrap();
        assert!(stored.has_untracked_cache());
        println!(
            "RESULT template.bake status_ms={:.0} index_bytes={} (through an overlay over a plain directory)",
            bake.as_secs_f64() * 1e3,
            baked.len()
        );

        // With the template: a copy and two patches.
        report("template", &create_many(true));

        // A worktree made from the template: stock git accepts it, its
        // first status is clean, reads no directory and writes nothing.
        let created = lifecycle.create(&spec).unwrap();
        assert!(created.template_hit);
        let slot = Slot::new(1).unwrap().path(&config.node.slot_root);
        let index = gitdir::index_path(&volume.gitdir(created.record.id));
        let delivered = std::fs::read(&index).unwrap();
        let trace = scratch.join("trace.json");
        let mut status_ms = Vec::new();
        let mut opened = None;
        for round in 0..5 {
            let _ = std::fs::remove_file(&trace);
            let started = Instant::now();
            let status = git.output(
                &slot,
                &["status", "--porcelain=v2"],
                &[
                    ("GIT_OPTIONAL_LOCKS", OsString::from("1")),
                    ("GIT_TRACE2_EVENT", OsString::from(&trace)),
                    ("GIT_TRACE2_EVENT_NESTING", OsString::from("10")),
                ],
            );
            status_ms.push(started.elapsed().as_secs_f64() * 1e3);
            assert!(
                status.success() && status.stdout.is_empty() && status.stderr.is_empty(),
                "{status:?}"
            );
            if round == 0 {
                opened = trace_count(&trace, "opendir");
            }
        }
        let rewritten = std::fs::read(&index).unwrap() != delivered;
        println!(
            "RESULT status.from_template first_ms={:.0} later_ms_min={:.0} opendir_first={opened:?} \
             index_rewritten={rewritten} load={}",
            status_ms[0],
            status_ms[1..].iter().copied().fold(f64::INFINITY, f64::min),
            load_average()
        );
        assert!(!rewritten, "a clean status wrote the index");
        println!(
            "RESULT create.stamp_waits total={} creates={}",
            counters.get(Counter::CreateStampWaits),
            2 * rounds + 2
        );

        for record in lifecycle.list().unwrap() {
            let removal = lifecycle.remove(record.id, true).unwrap();
            assert_eq!(reap_to_the_end(&lifecycle, &removal.reap.unwrap()), Reaped::Deleted);
        }
        let leaked: Vec<PathBuf> =
            before.leaked_since().into_iter().filter(|point| point.starts_with(&mounts)).collect();
        assert!(leaked.is_empty(), "mounts left: {leaked:?}");
    }
}
