//! The daemon behind the real `hr-holder`, on a real mount: start,
//! `EnsureSnapshot`, a READ completed by the fetcher, the warm counts, a
//! drain, a kill under load, the bound of a READ nobody answers, and the
//! `snapfs` binary's own start and stop (R-TEST-ON-THE-REAL-PLATFORM).
//!
//! They need Linux, root, `/dev/fuse` and the `hr-holder` binary beside
//! the `snapfs` binary (`scripts/vm-daemon-tests.sh` builds both);
//! elsewhere each prints `SKIPPED` and returns. Lines that start with
//! `KERNEL-FACT` or `RESULT` are the record: run with `--nocapture`.
//! Everything a test makes is under `/tmp/hr-p4b-snapfsd-<pid>-<name>/`
//! and is removed when it ends, also when it fails.
//!
//! The daemon of the first four tests is this test binary, started again
//! with `--exact daemon_child`: `hr_snapfs::daemon::run_with` over a
//! `FakeUpstream` that serves the fixture's stores, so that no network
//! server is needed and a test can hold the server's answers back (the
//! gate file). The last test runs the `snapfs` binary itself, whose gRPC
//! upstream has nobody to talk to.

#![cfg(target_os = "linux")]
// Helpers outside a test function unwrap too: a failed step of a test is
// a failed test.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use hr_api::Config;
use hr_api::control::{ClientError, call};
use hr_api::event::{Event, op, read_events};
use hr_api::snapfs::{EnsureSnapshot, SnapfsReply, SnapfsRequest};
use hr_common::error::{Classify, ErrorKind};
use hr_core::Oid;
use hr_fetch::FakeUpstream;
use hr_store::{BlobStore, TreeStore};
use hr_testkit::privilege::{Privileges, skip_unless};

use support::{Commit, Item, pattern, store_commit, tree_one, tree_two};

/// The view these tests mount and read: of the fixture's owner on real
/// root, of the one owner there is in a user namespace of one identity.
static VIEW: std::sync::LazyLock<hr_common::View> = std::sync::LazyLock::new(support::mounted_view);

/// How long a test waits for another process or thread. Nothing is
/// timed against it: reaching it is a failure.
const DEADLINE: Duration = Duration::from_secs(90);

/// How long a test may take before everything it started is taken away,
/// so that a request nobody answers fails the test instead of hanging it.
const WATCHDOG: Duration = Duration::from_secs(300);

/// A pause after which "nothing happened" is believed.
const QUIET: Duration = Duration::from_millis(300);

const ENV_CONFIG: &str = "HR_SNAPFS_TEST_CONFIG";
const ENV_SERVER: &str = "HR_SNAPFS_TEST_SERVER";
const ENV_COMMITS: &str = "HR_SNAPFS_TEST_COMMITS";
const ENV_GATE: &str = "HR_SNAPFS_TEST_GATE";

/// The entry point of the daemon under test. In an ordinary run the
/// variables are not set and this does nothing.
#[test]
fn daemon_child() {
    let (Ok(config), Ok(server), Ok(commits), Ok(gate)) = (
        std::env::var(ENV_CONFIG),
        std::env::var(ENV_SERVER),
        std::env::var(ENV_COMMITS),
        std::env::var(ENV_GATE),
    ) else {
        return;
    };
    let config = Config::load(Some(Path::new(&config)), &|_| None).unwrap();
    let server = PathBuf::from(server);
    let upstream = Arc::new(FakeUpstream::new(
        Arc::new(TreeStore::open_read_only(&server.join("trees")).unwrap()),
        Arc::new(BlobStore::open_read_only(&server.join("blobs")).unwrap()),
    ));
    for pair in commits.split(';').filter(|pair| !pair.is_empty()) {
        let (commit, root) = pair.split_once('=').unwrap();
        upstream.set_commit(commit.parse().unwrap(), root.parse().unwrap());
    }
    // The gate: while the file exists the server answers nothing. Each
    // state is acknowledged in a second file, so that the test knows
    // from when on it holds.
    {
        let (upstream, gate) = (Arc::clone(&upstream), PathBuf::from(gate));
        thread::spawn(move || {
            let ack = gate.with_extension("ack");
            let mut held = None;
            loop {
                let now = gate.exists();
                if held != Some(now) {
                    if now {
                        upstream.pause();
                    } else {
                        upstream.resume();
                    }
                    held = Some(now);
                    let text =
                        format!("{} {}", std::process::id(), if now { "held" } else { "open" });
                    let _ = fs::write(ack.with_extension("tmp"), &text)
                        .and_then(|()| fs::rename(ack.with_extension("tmp"), &ack));
                }
                thread::sleep(Duration::from_millis(2));
            }
        });
    }
    let code = match hr_snapfs::daemon::run_with(&config, upstream) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("daemon_child: {error} [{}]", error.code());
            i32::from(error.kind().exit_code())
        }
    };
    std::process::exit(code);
}

fn skip() -> bool {
    let privileges = Privileges::detect();
    match skip_unless(privileges.privileged_tier(), "Linux, root and /dev/fuse") {
        Some(reason) => {
            println!("{reason}");
            true
        }
        None => false,
    }
}

fn holder_binary() -> PathBuf {
    let path = std::env::var_os("HR_HOLDER_BIN").map_or_else(
        || Path::new(env!("CARGO_BIN_EXE_snapfs")).with_file_name("hr-holder"),
        PathBuf::from,
    );
    assert!(
        path.exists(),
        "no hr-holder at {}: build it with `cargo build -p hr-fuse --bin hr-holder` \
         or name it in HR_HOLDER_BIN",
        path.display()
    );
    path
}

/// A log file a child writes its standard error to.
#[derive(Clone)]
struct Log(PathBuf);

impl Log {
    fn lines(&self) -> Vec<String> {
        fs::read_to_string(&self.0).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    fn count(&self, part: &str) -> usize {
        self.lines().iter().filter(|line| line.contains(part)).count()
    }

    /// The first line that contains `part`, waiting for it.
    fn wait(&self, part: &str) -> String {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Some(line) = self.lines().into_iter().find(|line| line.contains(part)) {
                return line;
            }
            assert!(
                Instant::now() < deadline,
                "no {part:?} in {}: {:?}",
                self.0.display(),
                self.lines()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn wait_exit(what: &str, child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "{what} did not exit");
        thread::sleep(Duration::from_millis(5));
    }
}

fn signal(name: &str, child: &Child) {
    assert!(Command::new("kill").args([name, &child.id().to_string()]).status().unwrap().success());
}

fn start<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (done, result) = mpsc::channel();
    thread::Builder::new()
        .stack_size(128 * 1024)
        .spawn(move || {
            let _ = done.send(work());
        })
        .unwrap();
    result
}

fn finish<T>(what: &str, result: &mpsc::Receiver<T>) -> T {
    result.recv_timeout(DEADLINE).unwrap_or_else(|_| panic!("{what} did not finish"))
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "{what}: not within {DEADLINE:?}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn mounts_at(mountpoint: &Path) -> usize {
    let text = fs::read_to_string("/proc/self/mountinfo").unwrap();
    text.lines()
        .filter(|line| line.split(' ').nth(4).is_some_and(|at| Path::new(at) == mountpoint))
        .count()
}

fn load() -> String {
    fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "unknown".into(),
        |text| text.split(' ').take(3).collect::<Vec<_>>().join(" "),
    )
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

/// The numbers of a session that a test sets.
#[derive(Clone, Copy)]
struct Tuning {
    threads: u32,
    max_background: u16,
    park_timeout_ms: u64,
}

impl Default for Tuning {
    fn default() -> Tuning {
        // A park timeout far above what a loaded VM needs to start a
        // process: a test that wants the bound sets its own.
        Tuning { threads: 4, max_background: 256, park_timeout_ms: 120_000 }
    }
}

/// What `Stats` answered.
struct Stats {
    own: BTreeMap<String, u64>,
    holder: BTreeMap<String, u64>,
    holder_up: bool,
    gauges: BTreeMap<String, u64>,
}

/// A holder, the daemons started against it and their scratch
/// directory. Everything is killed, unmounted and removed on drop.
struct Stack {
    dir: PathBuf,
    config: Config,
    config_path: PathBuf,
    commits: Vec<Commit>,
    holder: Option<Child>,
    holder_log: Log,
    daemons: Vec<(Child, Log)>,
    done: Arc<AtomicBool>,
}

impl Stack {
    /// Store `trees` as the server's commits, write the configuration
    /// and start the holder.
    fn start(name: &str, trees: &[Vec<Item>], tuning: Tuning) -> Stack {
        let dir = PathBuf::from(format!("/tmp/hr-p4b-snapfsd-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("server")).unwrap();
        let commits: Vec<Commit> = {
            let server_trees = TreeStore::open(&dir.join("server/trees")).unwrap();
            let server_blobs = BlobStore::open(&dir.join("server/blobs")).unwrap();
            trees
                .iter()
                .zip(0xb1u8..)
                .map(|(items, id)| {
                    store_commit(&server_trees, &server_blobs, Oid::from_bytes([id; 20]), items)
                })
                .collect()
        };
        let text = format!(
            "[node]\nstate_dir = \"{dir}/state\"\nrun_dir = \"{dir}/run\"\nslot_root = \"{dir}/wt\"\n\
             [volume]\npath = \"{dir}/volume\"\n\
             [server]\nendpoint = \"http://127.0.0.1:9\"\nconnect_timeout_ms = 300\ncall_timeout_ms = 1000\n\
             [snapfs]\nthreads = {threads}\nmax_background = {background}\n\
             congestion_threshold = {congestion}\npark_timeout_ms = {park}\n\
             node_table_reserve_bytes = {reserve}\n",
            dir = dir.display(),
            threads = tuning.threads,
            background = tuning.max_background,
            congestion = tuning.max_background / 4 * 3,
            park = tuning.park_timeout_ms,
            reserve = 256u64 << 20,
        );
        Stack::launch(dir, &text, commits, WATCHDOG)
    }

    /// Write the configuration into `dir` and start the holder it names.
    fn launch(dir: PathBuf, config: &str, commits: Vec<Commit>, watchdog: Duration) -> Stack {
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.toml");
        fs::write(&config_path, config).unwrap();
        let config = Config::load(Some(&config_path), &|_| None).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let mut stack = Stack {
            holder_log: Log(dir.join("holder.log")),
            dir,
            config,
            config_path,
            commits,
            holder: None,
            daemons: Vec::new(),
            done,
        };
        stack.watchdog(watchdog);
        stack.start_holder();
        stack
    }

    /// A test that is not done at the watchdog's bound loses its mount
    /// and its processes: whatever it was blocked in fails.
    fn watchdog(&self, bound: Duration) {
        let (done, mnt) = (Arc::clone(&self.done), self.mnt());
        thread::spawn(move || {
            let deadline = Instant::now() + bound;
            while !done.load(Ordering::SeqCst) {
                if Instant::now() >= deadline {
                    println!("the test is not done after {bound:?}: aborting its mount");
                    force_unmount(&mnt);
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
        });
    }

    fn start_holder(&mut self) {
        let log = File::options().create(true).append(true).open(&self.holder_log.0).unwrap();
        let holder = Command::new(holder_binary())
            .args(self.config.holder_args())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        self.holder = Some(holder);
        self.holder_log.wait(" listens on ");
    }

    fn mnt(&self) -> PathBuf {
        self.dir.join("run/snap")
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("run/snapfs.sock")
    }

    fn gate(&self) -> PathBuf {
        self.dir.join("gate")
    }

    /// The directory of a commit in the view of the tests.
    fn root(&self, commit: &Commit) -> PathBuf {
        self.mnt().join(VIEW.to_string()).join(commit.id.to_string())
    }

    fn daemon_log(&self) -> Log {
        Log(self.dir.join(format!("snapfs-{}.log", self.daemons.len())))
    }

    /// Start a daemon over the fake server and wait until it serves.
    /// Returns its log and how long the start took.
    fn daemon(&mut self) -> (Log, Duration) {
        let log = self.daemon_log();
        let commits: Vec<String> =
            self.commits.iter().map(|commit| format!("{}={}", commit.id, commit.root)).collect();
        let began = Instant::now();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "daemon_child", "--nocapture", "--test-threads=1"])
            .env(ENV_CONFIG, &self.config_path)
            .env(ENV_SERVER, self.dir.join("server"))
            .env(ENV_COMMITS, commits.join(";"))
            .env(ENV_GATE, self.gate())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log.0).unwrap())
            .spawn()
            .unwrap();
        self.daemons.push((child, log.clone()));
        log.wait(" serves on ");
        (log, began.elapsed())
    }

    /// Start the `snapfs` binary and return it with its log; the caller
    /// waits for what it expects of it.
    fn binary(&mut self, config: &Path) -> Log {
        let log = self.daemon_log();
        let child = Command::new(env!("CARGO_BIN_EXE_snapfs"))
            .arg("--config")
            .arg(config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log.0).unwrap())
            .spawn()
            .unwrap();
        self.daemons.push((child, log.clone()));
        log
    }

    fn last(&mut self) -> &mut Child {
        &mut self.daemons.last_mut().unwrap().0
    }

    /// Hold the server's answers back, or let them go, and wait until
    /// the newest daemon says so.
    fn hold(&mut self, held: bool) {
        if held {
            fs::write(self.gate(), b"").unwrap();
        } else {
            let _ = fs::remove_file(self.gate());
        }
        let want = format!("{} {}", self.last().id(), if held { "held" } else { "open" });
        let ack = self.gate().with_extension("ack");
        until("the gate", || fs::read_to_string(&ack).is_ok_and(|text| text == want));
    }

    fn request(&self, request: &SnapfsRequest) -> Result<SnapfsReply, ClientError> {
        self.request_within(request, DEADLINE)
    }

    fn request_within(
        &self,
        request: &SnapfsRequest,
        bound: Duration,
    ) -> Result<SnapfsReply, ClientError> {
        let mut stream = UnixStream::connect(self.socket())
            .map_err(|error| ClientError::Frame(hr_common::frame::FrameError::Io(error)))?;
        stream.set_read_timeout(Some(bound)).unwrap();
        call(&mut stream, request)
    }

    fn ensure(&self, commit: &Commit) -> (u64, u64) {
        let request = SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
            view: *VIEW,
            commit: commit.id,
            root_tree: Some(commit.root),
            timeout_ms: 60_000,
        });
        let SnapfsReply::Snapshot { root_tree, net_requests, pin, .. } =
            self.request(&request).unwrap()
        else {
            panic!("not a snapshot reply");
        };
        assert_eq!(root_tree, commit.root);
        (net_requests, pin)
    }

    fn stats(&self) -> Stats {
        let SnapfsReply::Stats { mut processes, gauges } =
            self.request(&SnapfsRequest::Stats).unwrap()
        else {
            panic!("not a stats reply");
        };
        let holder = processes.pop().unwrap();
        let own = processes.pop().unwrap();
        assert_eq!((own.process.as_str(), holder.process.as_str()), ("snapfs", "hr-holder"));
        Stats { own: own.counters, holder: holder.counters, holder_up: holder.up, gauges }
    }

    fn count(&self, name: &str) -> u64 {
        self.stats().own[name]
    }

    /// The events the daemons wrote so far.
    fn events(&self) -> Vec<Event> {
        let path = self.config.node_layout().events("snapfs");
        let text = fs::read_to_string(path).unwrap_or_default();
        read_events(&text).unwrap()
    }

    /// Ask the newest daemon to drain and wait for its exit.
    fn drain(&mut self) -> ExitStatus {
        assert_eq!(self.request(&SnapfsRequest::Drain).unwrap(), SnapfsReply::Done);
        wait_exit("the draining snapfs", self.last())
    }

    /// Stop the holder with SIGTERM and check that it left nothing.
    fn stop_holder(&mut self) {
        let mut holder = self.holder.take().unwrap();
        signal("-TERM", &holder);
        let status = wait_exit("hr-holder", &mut holder);
        assert!(status.success(), "{status:?} {:?}", self.holder_log.lines());
        assert_eq!(mounts_at(&self.mnt()), 0, "the mount is gone");
    }

    /// The end of a test that passed: nothing is mounted, nothing runs.
    fn close(mut self) {
        if self.holder.is_some() {
            self.stop_holder();
        }
        for (child, _) in &mut self.daemons {
            assert!(child.try_wait().unwrap().is_some(), "a daemon still runs");
        }
        self.done.store(true, Ordering::SeqCst);
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

/// Abort the session behind a mount point and take the mount away: every
/// request in flight fails, and every reader returns.
fn force_unmount(mnt: &Path) {
    let _ = Command::new("umount").arg("-f").arg(mnt).output();
    let _ = Command::new("umount").arg("-l").arg(mnt).output();
}

impl Drop for Stack {
    fn drop(&mut self) {
        if self.done.swap(true, Ordering::SeqCst) {
            return;
        }
        for (child, log) in &mut self.daemons {
            let _ = child.kill();
            let _ = child.wait();
            if thread::panicking() {
                println!("{}: {:#?}", log.0.display(), log.lines());
            }
        }
        if let Some(mut holder) = self.holder.take() {
            let _ = holder.kill();
            let _ = holder.wait();
        }
        while mounts_at(&self.mnt()) > 0 {
            force_unmount(&self.mnt());
        }
        if thread::panicking() {
            println!("holder log: {:#?}", self.holder_log.lines());
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn paths(commit: &Commit) -> Vec<String> {
    commit.paths.keys().map(|path| String::from_utf8(path.clone()).unwrap()).collect()
}

/// The regular files of a commit whose content the server holds.
fn files(commit: &Commit) -> Vec<String> {
    paths(commit)
        .into_iter()
        .filter(|path| {
            let expected = commit.at(path);
            let regular = expected.entry.as_ref().is_some_and(|entry| {
                matches!(entry.as_ref().mode(), hr_core::Mode::Regular | hr_core::Mode::Executable)
            });
            regular && expected.present && expected.content.is_some()
        })
        .collect()
}

/// A tree without the items whose blobs the server does not hold.
fn whole(items: Vec<Item>) -> Vec<Item> {
    items
        .into_iter()
        .filter(|item| !matches!(item, Item::Absent(..) | Item::AbsentLink(..)))
        .map(|item| match item {
            Item::Dir(name, items) => Item::Dir(name, whole(items)),
            other => other,
        })
        .collect()
}

/// A commit of `dirs` directories with `files` files each; every file
/// has its own content.
fn wide_tree(dirs: u32, files: u32) -> Vec<Item> {
    (0..dirs)
        .map(|dir| {
            let files = (0..files)
                .map(|file| {
                    Item::File(
                        format!("f{file:03}"),
                        pattern(dir * 1_000 + file, 1_500 + file as usize),
                    )
                })
                .collect();
            Item::Dir(format!("d{dir:02}"), files)
        })
        .collect()
}

/// `lstat` of every path against the stat contract, and the content of
/// everything the server holds. Returns the number of paths.
fn verify(root: &Path, commit: &Commit) -> usize {
    let mut checked = 0;
    for path in paths(commit) {
        let full = if path.is_empty() { root.to_path_buf() } else { root.join(&path) };
        let meta = fs::symlink_metadata(&full).unwrap_or_else(|error| panic!("{path}: {error}"));
        let want = commit.stat_in(&path, *VIEW);
        assert_eq!(meta.ino(), want.ino, "{path}: st_ino");
        assert_eq!(meta.mode(), want.mode, "{path}: st_mode");
        assert_eq!(meta.size(), want.size, "{path}: st_size");
        assert_eq!((meta.mtime(), meta.mtime_nsec()), (want.mtime_sec, 0), "{path}: st_mtime");
        assert_eq!((meta.ctime(), meta.ctime_nsec()), (want.ctime_sec, 0), "{path}: st_ctime");
        assert_eq!((meta.uid(), meta.gid()), (want.uid, want.gid), "{path}: owner");
        assert_eq!(meta.nlink(), if meta.is_dir() { 2 } else { 1 }, "{path}: st_nlink");
        checked += 1;
        let expected = commit.at(&path);
        let Some(content) = &expected.content else { continue };
        if meta.file_type().is_symlink() {
            match fs::read_link(&full) {
                Ok(target) => {
                    assert!(expected.present, "{path}: a link the server lacks was read");
                    assert_eq!(target.to_str().unwrap().as_bytes(), content.as_slice(), "{path}");
                }
                Err(error) => {
                    assert!(!expected.present, "{path}: {error}");
                    assert_eq!(error.raw_os_error(), Some(5), "{path}: {error}");
                }
            }
        } else {
            match fs::read(&full) {
                Ok(read) => {
                    assert!(expected.present, "{path}: a blob the server lacks was read");
                    assert!(read == *content, "{path}: content");
                }
                // What the server does not hold fails closed.
                Err(error) => {
                    assert!(!expected.present, "{path}: {error}");
                    assert_eq!(error.raw_os_error(), Some(5), "{path}: {error}");
                }
            }
        }
    }
    checked
}

/// The arguments of the warm `rg` pass: one thread, every file.
const RG: &[&str] = &["-j1", "-l", "--no-ignore", "--hidden", "quick brown"];

/// Run a tool over a commit until two passes send equal request counts
/// (the fixed point B-WARM-DAEMON-ROUNDTRIPS is defined at) and return
/// that count. Every pass is printed.
fn warm(stack: &Stack, root: &Path, tool: &str, args: &[&str]) -> u64 {
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let mut passes: Vec<u64> = Vec::new();
    loop {
        let before = stack.count("snapfs.roundtrips");
        let output = Command::new(tool).args(args).arg(root).output().unwrap();
        passes.push(stack.count("snapfs.roundtrips") - before);
        let (count, last) = (passes.len(), passes[passes.len() - 1]);
        println!(
            "RESULT snapfs_daemon_{tool}_requests {last} requests pass={count},\
             output_bytes={},fixture=tests/support,kernel={}",
            output.stdout.len(),
            kernel.trim()
        );
        if count >= 2 && passes[count - 2] == last {
            return last;
        }
        assert!(count < 8, "{tool} does not reach a fixed point: {passes:?}");
    }
}

#[test]
fn the_daemon_serves_fetched_commits_behind_the_holder_and_drains() {
    if skip() {
        return;
    }
    // The first commit names three blobs the server does not hold; the
    // second is whole.
    let mut stack = Stack::start("serve", &[tree_one(), whole(tree_two())], Tuning::default());
    let (one, two) = (stack.commits[0].clone(), stack.commits[1].clone());
    assert_eq!(mounts_at(&stack.mnt()), 1);
    let session = stack.holder_log.wait(" listens on ");
    let (first_log, _) = stack.daemon();

    // The daemon took the holder's session; it did not mount.
    assert_eq!(mounts_at(&stack.mnt()), 1);
    let SnapfsReply::Hello { session: generation, store_format, fuse_minor, .. } =
        stack.request(&SnapfsRequest::Hello).unwrap()
    else {
        panic!("not a hello reply");
    };
    assert!(session.contains(&format!("session {generation:016x}")), "{session}");
    assert!(first_log.wait(" serves on ").contains(&format!("session {generation:016x}")));
    assert_eq!(store_format, hr_store::FORMAT_VERSION);
    assert!(fuse_minor >= 40);
    let mode = fs::metadata(stack.socket()).unwrap().mode();
    assert_eq!(mode & 0o777, 0o600, "the control socket is the agent's alone");
    let version = fs::read_to_string(stack.dir.join("state/store/VERSION")).unwrap();
    assert_eq!(version, format!("{}\n", hr_store::FORMAT_VERSION));

    // A commit whose trees are not on the node is absent, and is asked
    // for again once they are.
    assert_eq!(fs::symlink_metadata(stack.root(&one)).unwrap_err().raw_os_error(), Some(2));
    assert_eq!(stack.ensure(&one).0, 1);
    assert_eq!(stack.ensure(&two).0, 1);
    assert_eq!(stack.ensure(&one).0, 0);
    assert_eq!(stack.stats().gauges["snapfs.pins"], 3);

    // Every path of both commits: the stat contract, and content that
    // was absent until its READ parked and the fetcher brought it.
    let checked = verify(&stack.root(&one), &one) + verify(&stack.root(&two), &two);
    assert_eq!(checked, one.paths.len() + two.paths.len());
    let stats = stack.stats();
    assert!(stats.own["snapfs.miss.parked"] >= 1);
    assert!(stats.own["fetch.blob.batches"] >= 1);
    // The three blobs the server does not hold failed closed.
    assert!(stats.own["snapfs.reply.eio"] >= 3);
    assert!(stats.holder_up);
    assert_eq!(stats.holder["holder.handovers"], 1);
    assert_eq!(stats.holder["holder.expired"], 0);
    println!(
        "KERNEL-FACT daemon behind hr-holder: {checked} paths of two commits verified; \
         parked={} batches={} requests={} eio={} nodes={}",
        stats.own["snapfs.miss.parked"],
        stats.own["fetch.blob.batches"],
        stats.own["fetch.requests"],
        stats.own["snapfs.reply.eio"],
        stats.gauges["snapfs.nodes"],
    );

    // Warm passes over the whole commit: until two send equal counts.
    let root = stack.root(&two);
    let find = warm(&stack, &root, "find", &[]);
    let rg = warm(&stack, &root, "rg", RG);
    assert!(find <= 1, "find: {find}");
    assert_eq!(rg, 0, "rg");

    // A planned restart: the daemon answers, tells the holder and goes.
    let nodes = stack.stats().gauges["snapfs.nodes"];
    let status = stack.drain();
    assert!(status.success(), "{status:?}");
    first_log.wait("drained on a request: 0 parked reads left to the holder");
    assert!(!stack.socket().exists());
    stack.holder_log.wait("wrote the resend notification");
    // What the kernel has cached needs no snapfs.
    let cached = fs::read(stack.root(&two).join("text.txt")).unwrap();
    assert!(cached == *two.at("text.txt").content.as_ref().unwrap());

    // The next daemon adopts the node table and the store: the commits
    // are there with no request to the server, and the warm pass is
    // still silent.
    let (_, restart) = stack.daemon();
    let stats = stack.stats();
    assert_eq!(stats.gauges["snapfs.nodes"], nodes);
    assert_eq!(stats.holder["holder.handovers"], 2);
    assert_eq!(stats.own["fetch.requests"], 0);
    assert_eq!(verify(&stack.root(&two), &two), two.paths.len());
    let again = warm(&stack, &root, "rg", RG);
    assert_eq!(again, 0);
    assert_eq!(stack.ensure(&one).0, 0);
    println!("RESULT snapfs_daemon_restart_ms {:.1} ms idle=true,load={}", ms(restart), load());

    let starts: Vec<Event> =
        stack.events().into_iter().filter(|event| event.op == op::SNAPFS_START).collect();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[1].fields["session"], format!("{generation:016x}"));
    assert_eq!(starts[1].fields["nodes"], nodes);

    assert!(stack.drain().success());
    stack.close();
}

/// The rootless tier has one owner: the daemon refuses to make a
/// snapshot mountable in the view of any other, with the kind a caller
/// acts on, and shows no such view.
#[test]
fn the_daemon_refuses_a_view_of_an_owner_that_does_not_exist_here() {
    if skip() {
        return;
    }
    if let Some(why) = hr_testkit::privilege::skip_unless_one_identity(
        "a daemon that refuses the view of an unmapped owner",
    ) {
        println!("{why}");
        return;
    }
    let mut stack = Stack::start("owners", &[whole(tree_two())], Tuning::default());
    let commit = stack.commits[0].clone();
    let (log, _) = stack.daemon();
    log.wait(" serves on ");
    // The one owner's view is made and read.
    stack.ensure(&commit);
    assert!(verify(&stack.root(&commit), &commit) > 0);
    // Any other owner: refused as unsupported, nothing pinned, nothing
    // shown.
    let other = support::VIEW;
    assert_ne!(other, *VIEW);
    let request = SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
        view: other,
        commit: commit.id,
        root_tree: Some(commit.root),
        timeout_ms: 5_000,
    });
    let ClientError::Frame(hr_common::frame::FrameError::Remote(info)) =
        stack.request(&request).unwrap_err()
    else {
        panic!("not a remote error");
    };
    assert_eq!(
        (info.kind, info.code.as_str()),
        (ErrorKind::Unsupported, "snapfs.view_unsupported")
    );
    assert!(info.message.contains("does not exist in the user namespace"), "{info}");
    let absent = fs::symlink_metadata(stack.mnt().join(other.to_string())).unwrap_err();
    assert_eq!(absent.kind(), std::io::ErrorKind::NotFound);
    assert!(stack.drain().success());
    stack.close();
}

#[test]
fn a_daemon_killed_under_load_is_replaced_and_no_reader_sees_an_error() {
    if skip() {
        return;
    }
    let mut stack = Stack::start("kill", &[wide_tree(40, 50)], Tuning::default());
    let commit = stack.commits[0].clone();
    stack.daemon();
    stack.ensure(&commit);
    let root = stack.root(&commit);
    let all = files(&commit);
    assert_eq!(all.len(), 2_000);
    // One file is read before anything else: it is in the page cache.
    let cached = root.join("d00/f000");
    let cached_content = commit.at("d00/f000").content.clone().unwrap();
    assert!(fs::read(&cached).unwrap() == cached_content);

    // From here the server answers nothing: what the first read did
    // not bring with it stays absent.
    stack.hold(true);
    let parked_before = stack.count("snapfs.miss.parked");

    // Four readers walk disjoint quarters of the tree for the first
    // time: every file is a LOOKUP and a READ the daemon must answer.
    let progress = Arc::new(AtomicUsize::new(0));
    let failures = Arc::new(AtomicUsize::new(0));
    let readers: Vec<mpsc::Receiver<()>> = (0..4)
        .map(|reader| {
            let (root, commit) = (root.clone(), commit.clone());
            let (progress, failures) = (Arc::clone(&progress), Arc::clone(&failures));
            let mine: Vec<String> = all
                .iter()
                .skip(reader)
                .step_by(4)
                .filter(|path| *path != "d00/f000")
                .cloned()
                .collect();
            start(move || {
                for path in mine {
                    match fs::read(root.join(&path)) {
                        Ok(read) if read == *commit.at(&path).content.as_ref().unwrap() => {}
                        other => {
                            println!("reader failed on {path}: {:?}", other.map(|read| read.len()));
                            failures.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    progress.fetch_add(1, Ordering::SeqCst);
                }
            })
        })
        .collect();

    // Each reader has run into a file whose blob is absent, and the
    // server answers nothing: four READs are parked in the daemon.
    until("every reader to park", || stack.count("snapfs.miss.parked") >= parked_before + 4);
    let at_kill = progress.load(Ordering::SeqCst);
    assert!(at_kill < 1_999, "the readers were done before the kill");
    let resends = stack.holder_log.count("wrote the resend notification");
    let killed = Instant::now();
    stack.last().kill().unwrap();
    wait_exit("the killed snapfs", stack.last());
    until("the holder to notice", || {
        stack.holder_log.count("wrote the resend notification") > resends
    });
    fs::remove_file(stack.gate()).unwrap();

    // A name the kernel has not seen, asked for while no daemon runs:
    // its LOOKUP is parked by the holder.
    let late_path = "d39/f049";
    let late = start({
        let full = root.join(late_path);
        move || fs::read(full)
    });

    // Nobody answers now. The readers wait; none fails, none ends.
    thread::sleep(QUIET);
    assert!(late.try_recv().is_err());
    let waiting = progress.load(Ordering::SeqCst);
    assert_eq!(failures.load(Ordering::SeqCst), 0);
    assert!(readers.iter().all(|reader| reader.try_recv().is_err()));
    // A path the kernel has cached needs no daemon.
    assert!(fs::read(&cached).unwrap() == cached_content);
    assert_eq!(fs::symlink_metadata(&cached).unwrap().size(), cached_content.len() as u64);

    // The next daemon takes the session and the readers go on.
    let down = killed.elapsed();
    let restart = Instant::now();
    let (_, start_time) = stack.daemon();
    until("a parked reader to go on", || progress.load(Ordering::SeqCst) > waiting);
    let resumed = restart.elapsed();
    for reader in &readers {
        finish("a reader", reader);
    }
    let late = finish("the reader of the late name", &late).unwrap();
    assert!(late == *commit.at(late_path).content.as_ref().unwrap());
    assert_eq!(failures.load(Ordering::SeqCst), 0, "a reader saw an error");
    assert_eq!(progress.load(Ordering::SeqCst), 1_999);

    let stats = stack.stats();
    assert_eq!(stats.holder["holder.handovers"], 2);
    assert!(stats.holder["holder.resends"] >= 1);
    assert_eq!(stats.holder["holder.expired"], 0);
    assert_eq!(stats.own["snapfs.reply.eio"], 0);
    let events = stack.events();
    let start_event = events.iter().rev().find(|event| event.op == op::SNAPFS_START).unwrap();
    // What the holder had parked when the daemon came: the readers'
    // requests, which the kernel sent again after the kill.
    let parked = start_event.fields["parked"].as_u64().unwrap();
    // Four READs the dead daemon had parked and the late LOOKUP.
    assert!(parked >= 5, "{start_event:?}");
    assert!(start_event.fields["nodes"].as_u64().unwrap() >= at_kill as u64);
    println!(
        "RESULT snapfs_daemon_kill_restart_ms {:.1} ms start_to_serving,\
         start_to_first_read_ms={:.1},without_a_daemon_ms={:.0},files_before_kill={at_kill},\
         held_by_holder={parked},holder_resends={},load={}",
        ms(start_time),
        ms(resumed),
        ms(down),
        stats.holder["holder.resends"],
        load()
    );
    // The whole tree is as the model says, after all of it.
    assert_eq!(verify(&root, &commit), commit.paths.len());
    assert!(stack.drain().success());
    stack.close();
}

#[test]
fn a_drain_with_a_thousand_parked_reads_hands_them_to_the_next_daemon() {
    if skip() {
        return;
    }
    const READS: usize = 1_000;
    // The kernel sends at most `max_background` read-ahead READs at
    // once: above the count of this drill, so that every one of them is
    // parked in the daemon and none waits in the kernel.
    let tuning = Tuning { max_background: 2_048, ..Tuning::default() };
    let mut stack = Stack::start("drain", &[wide_tree(20, 50)], tuning);
    let commit = stack.commits[0].clone();
    let (first_log, _) = stack.daemon();
    stack.ensure(&commit);
    let root = stack.root(&commit);
    let all = files(&commit);
    assert_eq!(all.len(), READS);
    // Every name is looked up first: what parks later is READs alone.
    for path in &all {
        fs::symlink_metadata(root.join(path)).unwrap();
    }
    assert_eq!(stack.count("snapfs.miss.parked"), 0);

    stack.hold(true);
    let done = Arc::new(AtomicUsize::new(0));
    let readers: Vec<mpsc::Receiver<bool>> = all
        .iter()
        .map(|path| {
            let (full, done) = (root.join(path), Arc::clone(&done));
            let content = commit.at(path).content.clone().unwrap();
            start(move || {
                let read = fs::read(full);
                done.fetch_add(1, Ordering::SeqCst);
                read.is_ok_and(|read| read == content)
            })
        })
        .collect();
    until("every READ to park", || stack.count("snapfs.miss.parked") >= READS as u64);
    let stats = stack.stats();
    assert_eq!(stats.own["snapfs.miss.parked"], READS as u64);
    assert_eq!(done.load(Ordering::SeqCst), 0);

    // The planned restart: the first daemon goes with 1,000 READs
    // unanswered. It writes nothing to the kernel for them.
    let began = Instant::now();
    let status = stack.drain();
    assert!(status.success(), "{status:?}");
    let drained = began.elapsed();
    first_log.wait(&format!("drained on a request: {READS} parked reads left to the holder"));
    stack.holder_log.wait("wrote the resend notification");
    thread::sleep(QUIET);
    assert_eq!(done.load(Ordering::SeqCst), 0, "a reader returned during the drain");

    // The next daemon gets every one of them again, with its age, and
    // answers it.
    fs::remove_file(stack.gate()).unwrap();
    let restart = Instant::now();
    let (_, start_time) = stack.daemon();
    let mut right = 0;
    for reader in &readers {
        right += usize::from(finish("a parked reader", reader));
    }
    let answered = restart.elapsed();
    assert_eq!(right, READS, "every reader got its bytes, none an error");

    let stats = stack.stats();
    assert_eq!(stats.own["snapfs.reply.eio"], 0);
    assert_eq!(stats.own["snapfs.miss.timeouts"], 0);
    assert_eq!(stats.holder["holder.expired"], 0);
    assert_eq!(stats.holder["holder.handovers"], 2);
    let events = stack.events();
    let starts: Vec<&Event> = events.iter().filter(|event| event.op == op::SNAPFS_START).collect();
    assert_eq!(starts.len(), 2);
    // The ages the first daemon gave the holder came back to the second.
    assert_eq!(starts[1].fields["parked"], READS);
    assert!(
        events
            .iter()
            .any(|event| event.op == op::CONTROL_REQUEST && event.fields["request"] == "drain")
    );
    println!(
        "RESULT snapfs_daemon_drain_restart_ms {:.1} ms parked_reads={READS},\
         drain_ms={:.1},start_to_serving_ms={:.1},start_to_all_answered_ms={:.1},load={}",
        ms(answered),
        ms(drained),
        ms(start_time),
        ms(answered),
        load()
    );
    assert!(stack.drain().success());
    stack.close();
}

#[test]
fn a_read_left_by_a_drain_fails_at_its_bound_and_the_error_is_not_cached() {
    if skip() {
        return;
    }
    const PARK: Duration = Duration::from_millis(2_000);
    let tuning = Tuning { park_timeout_ms: 2_000, ..Tuning::default() };
    let mut stack = Stack::start("bound", &[wide_tree(1, 4)], tuning);
    let commit = stack.commits[0].clone();
    stack.daemon();
    stack.ensure(&commit);
    let path = stack.root(&commit).join("d00/f001");
    fs::symlink_metadata(&path).unwrap();

    stack.hold(true);
    let began = Instant::now();
    let reader = start({
        let path = path.clone();
        move || fs::read(path)
    });
    until("the READ to park", || stack.count("snapfs.miss.parked") == 1);
    // The daemon leaves, and no daemon comes: the holder has the READ's
    // age and fails it one park timeout after it was first read. The
    // kernel asks a second time inside the same read(2), so the reader
    // waits out a second bound.
    assert!(stack.drain().success());
    let error = finish("the abandoned reader", &reader).unwrap_err();
    let waited = began.elapsed();
    assert_eq!(error.raw_os_error(), Some(5), "{error}");
    assert!(waited >= PARK, "failed after {waited:?}, before the bound");
    println!(
        "KERNEL-FACT a READ left by a drain failed with EIO after {:.0} ms \
         (park timeout {} ms, load {})",
        ms(waited),
        PARK.as_millis(),
        load()
    );

    // The error was not cached: the next daemon serves the file.
    fs::remove_file(stack.gate()).unwrap();
    stack.daemon();
    let content = commit.at("d00/f001").content.clone().unwrap();
    assert!(fs::read(&path).unwrap() == content);
    let stats = stack.stats();
    assert!(stats.holder["holder.expired"] >= 1);
    assert_eq!(stats.own["snapfs.reply.eio"], 0);
    assert!(stack.drain().success());
    stack.close();
}

#[test]
fn a_read_that_failed_at_its_bound_is_asked_of_the_server_again_by_the_next_read() {
    if skip() {
        return;
    }
    const PARK: Duration = Duration::from_millis(2_000);
    let tuning = Tuning { park_timeout_ms: 2_000, ..Tuning::default() };
    // Two commits: the fetch of a blob brings its neighbours in the
    // commit with it, and each part needs a blob still absent.
    let link = vec![Item::Link("link".into(), "nowhere".into())];
    let mut stack = Stack::start("uncached", &[wide_tree(1, 4), link], tuning);
    let commit = stack.commits[0].clone();
    stack.daemon();
    stack.ensure(&commit);
    let path = stack.root(&commit).join("d00/f002");
    fs::symlink_metadata(&path).unwrap();
    let content = commit.at("d00/f002").content.clone().unwrap();

    // The server takes the request and never answers: a hung server.
    // One thread reads the file three times, each read right after the
    // one before it failed.
    stack.hold(true);
    let reader = start({
        let path = path.clone();
        move || {
            let read = || {
                let began = Instant::now();
                let told =
                    fs::read(&path).map(|read| read == content).map_err(|e| e.raw_os_error());
                (told, began.elapsed())
            };
            [read(), read(), read()]
        }
    });
    // The first read(2): the kernel asks twice inside it, the
    // read-ahead and then the page again, and each READ parks and waits
    // out the bound. The second read(2) finds the page it failed to
    // fill and asks once. The third must park like them: the error of
    // the second is not cached (ADR 0009), also not for the thread that
    // was just told it, and also not for a moment.
    let early = parked_or_done(&stack, 4, &reader);
    assert!(early.is_none(), "the third read did not wait for the blob: {early:?}");
    let stats = stack.stats();
    assert_eq!(stats.own["snapfs.miss.timeouts"], 3);
    assert_eq!(stats.own["snapfs.reply.eio"], 3);
    stack.hold(false);
    let [first, second, third] = finish("the thread that read three times", &reader);
    assert_eq!((first.0, second.0, third.0), (Err(Some(5)), Err(Some(5)), Ok(true)));
    assert!(first.1 >= PARK && second.1 >= PARK, "failed before the bound: {first:?} {second:?}");
    println!(
        "KERNEL-FACT a read(2) of an absent blob with a hung server failed with EIO after \
         {:.0} ms (two READs), the same thread's next read(2) after {:.0} ms (one READ); park \
         timeout {} ms, load {}",
        ms(first.1),
        ms(second.1),
        PARK.as_millis(),
        load()
    );
    let stats = stack.stats();
    assert_eq!(stats.own["snapfs.miss.parked"], 4);
    assert_eq!(stats.own["snapfs.miss.timeouts"], 3);
    assert_eq!(stats.own["snapfs.reply.eio"], 3);

    // A READLINK is asked once: its caller waits one bound, and its next
    // readlink(2) parks.
    let commit = stack.commits[1].clone();
    stack.ensure(&commit);
    let path = stack.root(&commit).join("link");
    fs::symlink_metadata(&path).unwrap();
    stack.hold(true);
    let began = Instant::now();
    let error = fs::read_link(&path).unwrap_err();
    let waited = began.elapsed();
    assert_eq!(error.raw_os_error(), Some(5), "{error}");
    assert!(waited >= PARK && waited < PARK + PARK / 2, "a readlink(2) waited {waited:?}");
    println!(
        "KERNEL-FACT a readlink(2) whose READLINK is answered EIO costs one READLINK: failed \
         after {:.0} ms (park timeout {} ms)",
        ms(waited),
        PARK.as_millis()
    );
    let again = start({
        let path = path.clone();
        move || fs::read_link(path).map_err(|error| error.raw_os_error())
    });
    let early = parked_or_done(&stack, 6, &again);
    assert!(early.is_none(), "the next readlink(2) did not wait for the blob: {early:?}");
    stack.hold(false);
    assert_eq!(finish("the readlink, again", &again), Ok(PathBuf::from("nowhere")));
    let stats = stack.stats();
    assert_eq!(stats.own["snapfs.miss.parked"], 6);
    assert_eq!(stats.own["snapfs.miss.timeouts"], 4);
    assert_eq!(stats.own["snapfs.reply.eio"], 4);
    assert!(stack.drain().success());
    stack.close();
}

/// Wait until snapfs has parked `parked` READs in all, or until the
/// reader has ended without that: then its result is returned.
fn parked_or_done<T>(stack: &Stack, parked: u64, reader: &mpsc::Receiver<T>) -> Option<T> {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if stack.count("snapfs.miss.parked") >= parked {
            return None;
        }
        if let Ok(result) = reader.try_recv() {
            return Some(result);
        }
        assert!(Instant::now() < deadline, "no READ parked and no reader ended in {DEADLINE:?}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn the_binary_takes_the_session_and_ends_on_a_signal_or_with_the_session() {
    if skip() {
        return;
    }
    let mut stack = Stack::start("binary", &[wide_tree(1, 1)], Tuning::default());
    let commit = stack.commits[0].clone();
    let config = stack.config_path.clone();

    // No holder: an error with its own exit code; snapfs never mounts.
    let lonely = stack.dir.join("lonely.toml");
    let text = fs::read_to_string(&config).unwrap().replace("/run\"", "/norun\"");
    fs::write(&lonely, text.replace("/state\"", "/lonely\"")).unwrap();
    let log = stack.binary(&lonely);
    let status = wait_exit("snapfs without a holder", stack.last());
    assert_eq!(status.code(), Some(i32::from(ErrorKind::Unavailable.exit_code())));
    assert!(log.wait("no holder at").contains("[snapfs.daemon.no_holder]"));
    assert_eq!(mounts_at(&stack.dir.join("norun/snap")), 0);

    // A store of another format version.
    fs::write(stack.dir.join("lonely/store/VERSION"), "999\n").unwrap();
    let log = stack.binary(&lonely);
    let status = wait_exit("snapfs over another store format", stack.last());
    assert_eq!(status.code(), Some(i32::from(ErrorKind::Unsupported.exit_code())));
    log.wait("[snapfs.daemon.store_format]");

    // A bad command line.
    let usage = Command::new(env!("CARGO_BIN_EXE_snapfs")).arg("--mount").output().unwrap();
    assert_eq!(usage.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&usage.stderr).contains("usage: snapfs"));

    // The real thing. Its server is nowhere, which costs it nothing
    // until something must be fetched.
    let log = stack.binary(&config);
    log.wait(" serves on ");
    assert!(matches!(stack.request(&SnapfsRequest::Hello), Ok(SnapfsReply::Hello { .. })));
    let stats = stack.stats();
    assert!(stats.holder_up);
    assert_eq!(stats.holder["holder.handovers"], 1);
    let request = SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
        view: *VIEW,
        commit: commit.id,
        root_tree: Some(commit.root),
        timeout_ms: 5_000,
    });
    let ClientError::Frame(hr_common::frame::FrameError::Remote(info)) =
        stack.request(&request).unwrap_err()
    else {
        panic!("not a remote error");
    };
    assert_eq!(info.kind, ErrorKind::Unavailable, "{info}");
    assert_eq!(stack.stats().gauges["snapfs.pins"], 0);

    // A second snapfs is refused by the store's lock, before it could
    // disturb the holder.
    let second = stack.binary(&config);
    let status = wait_exit("the second snapfs", stack.last());
    assert_eq!(status.code(), Some(i32::from(ErrorKind::Refused.exit_code())));
    second.wait("[snapfs.daemon.store_locked]");
    stack.daemons.swap_remove(stack.daemons.len() - 1);
    assert!(matches!(stack.request(&SnapfsRequest::Hello), Ok(SnapfsReply::Hello { .. })));

    // SIGTERM is a drain.
    signal("-TERM", stack.last());
    let status = wait_exit("snapfs after SIGTERM", stack.last());
    assert!(status.success(), "{status:?} {:?}", log.lines());
    log.wait("drained on a signal: 0 parked reads left to the holder");
    assert!(!stack.socket().exists());
    let events = stack.events();
    assert!(events.iter().any(|event| event.op == op::SNAPFS_START));
    assert!(events.iter().any(|event| {
        event.op == op::CONTROL_REQUEST
            && event.fields["request"] == "drain"
            && event.fields.get("source").is_some_and(|source| source == "signal")
    }));

    // A holder that dies takes the session with it: snapfs says so and
    // exits, for the service manager to start it against the next one.
    let log = stack.binary(&config);
    log.wait(" serves on ");
    let mut holder = stack.holder.take().unwrap();
    holder.kill().unwrap();
    holder.wait().unwrap();
    let status = wait_exit("snapfs after its holder", stack.last());
    assert_eq!(status.code(), Some(i32::from(ErrorKind::Unavailable.exit_code())));
    log.wait("[snapfs.daemon.session_gone]");
    // The dead mount is what the next holder detaches; here the test
    // does.
    while mounts_at(&stack.mnt()) > 0 {
        force_unmount(&stack.mnt());
    }
    stack.close();
}

const ENV_MONO_PLAIN: &str = "HR_SNAPFS_MONOREPO_PLAIN";
const ENV_MONO_ENDPOINT: &str = "HR_SNAPFS_MONOREPO_ENDPOINT";
const ENV_MONO_COMMIT: &str = "HR_SNAPFS_MONOREPO_COMMIT";
const ENV_MONO_STATE: &str = "HR_SNAPFS_MONOREPO_STATE";

/// The counters a pass added, zeros left out.
fn added(before: &Stats, after: &Stats) -> BTreeMap<String, u64> {
    after
        .own
        .iter()
        .filter_map(|(name, value)| {
            let grew = value - before.own.get(name).copied().unwrap_or(0);
            (grew > 0).then(|| (name.clone(), grew))
        })
        .collect()
}

/// Run a command and return how long it took and its standard output.
/// It must succeed and say nothing on standard error.
fn timed(command: &mut Command) -> (Duration, Vec<u8>) {
    let began = Instant::now();
    let output = command.output().unwrap();
    let took = began.elapsed();
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{command:?}: {:?} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(2_000)])
    );
    (took, output.stdout)
}

fn lines(output: &[u8]) -> usize {
    output.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()).count()
}

/// What a comparison of two trees covered.
#[derive(Default, Debug)]
struct Compared {
    directories: u64,
    files: u64,
    links: u64,
    bytes: u64,
}

/// Compare the mount's tree at `root` with the plain checkout at
/// `plain`, every path: the names of every directory, the type, the
/// executable bit, the size, the content byte for byte and the link
/// target; and, on the mount's side, the mode and the owner of the stat
/// contract. The checkout's own `.git` is not part of the commit.
fn compare(plain: &Path, root: &Path, view: hr_common::View) -> Compared {
    let mut compared = Compared::default();
    let mut pending = vec![PathBuf::new()];
    let names = |dir: &Path, top: bool| {
        let mut names: Vec<std::ffi::OsString> = fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| !(top && name == ".git"))
            .collect();
        names.sort();
        names
    };
    while let Some(dir) = pending.pop() {
        let top = dir.as_os_str().is_empty();
        let listed = names(&plain.join(&dir), top);
        assert_eq!(names(&root.join(&dir), false), listed, "the names in {}", dir.display());
        compared.directories += 1;
        for name in listed {
            let path = dir.join(name);
            let want = fs::symlink_metadata(plain.join(&path)).unwrap();
            let have = fs::symlink_metadata(root.join(&path))
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            let shown = path.display();
            assert_eq!(have.file_type(), want.file_type(), "{shown}: type");
            assert_eq!((have.uid(), have.gid()), (view.uid, view.gid), "{shown}: owner");
            if want.is_dir() {
                assert_eq!(have.mode(), 0o040_755, "{shown}: mode");
                pending.push(path);
            } else if want.file_type().is_symlink() {
                assert_eq!(have.mode(), 0o120_777, "{shown}: mode");
                assert_eq!(have.size(), want.size(), "{shown}: size");
                let target = fs::read_link(root.join(&path)).unwrap();
                assert_eq!(target, fs::read_link(plain.join(&path)).unwrap(), "{shown}: target");
                compared.links += 1;
            } else {
                let executable = want.mode() & 0o100 != 0;
                let mode = if executable { 0o100_755 } else { 0o100_644 };
                assert_eq!(have.mode(), mode, "{shown}: mode");
                assert_eq!(have.size(), want.size(), "{shown}: size");
                let content =
                    fs::read(root.join(&path)).unwrap_or_else(|error| panic!("{shown}: {error}"));
                assert!(content == fs::read(plain.join(&path)).unwrap(), "{shown}: content");
                compared.files += 1;
                compared.bytes += content.len() as u64;
            }
        }
    }
    compared
}

/// A directory of the mount bound to a mount point of its own, until it
/// is dropped.
struct Bound(PathBuf);

impl Bound {
    fn mount(source: &Path, at: &Path) -> Bound {
        fs::create_dir_all(at).unwrap();
        let status = Command::new("mount").arg("--bind").arg(source).arg(at).status().unwrap();
        assert!(status.success(), "mount --bind {} {}", source.display(), at.display());
        Bound(at.to_path_buf())
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        let plain = Command::new("umount").arg(&self.0).output();
        if !plain.is_ok_and(|output| output.status.success()) {
            let _ = Command::new("umount").arg("-l").arg(&self.0).output();
        }
    }
}

/// The whole tree of a commit of the monorepo, served by the `snapfs`
/// binary from a real `hyperrepo-server`, against a stock checkout; and
/// the request counts of fresh and warm `find` and `rg -j1 -l TODO`.
/// It runs when `scripts/vm-monorepo.sh` sets its four variables and
/// prints `SKIPPED` otherwise. Times are indications: the VM is shared.
#[test]
fn the_monorepo_equals_its_plain_checkout_and_is_silent_when_warm() {
    let (Ok(plain), Ok(endpoint), Ok(commit), Ok(state)) = (
        std::env::var(ENV_MONO_PLAIN),
        std::env::var(ENV_MONO_ENDPOINT),
        std::env::var(ENV_MONO_COMMIT),
        std::env::var(ENV_MONO_STATE),
    ) else {
        println!("SKIPPED: needs the monorepo; run scripts/vm-monorepo.sh on the Linux VM");
        return;
    };
    if skip() {
        return;
    }
    let plain = PathBuf::from(plain);
    let commit: Oid = commit.parse().unwrap();
    let dir = PathBuf::from(format!("/tmp/hr-p4b-snapfsd-{}-mono", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    // Every number is the configuration's default: c5 with 12 threads,
    // a park timeout of 10 s, a node table reservation of 1 GiB.
    let text = format!(
        "[node]\nstate_dir = \"{state}\"\nrun_dir = \"{dir}/run\"\nslot_root = \"{dir}/wt\"\n\
         [volume]\npath = \"{dir}/volume\"\n\
         [server]\nendpoint = \"{endpoint}\"\n[repo]\nname = \"monorepo\"\n",
        dir = dir.display(),
    );
    let mut stack = Stack::launch(dir, &text, Vec::new(), Duration::from_secs(3_600));
    let config = stack.config_path.clone();
    let log = stack.binary(&config);
    log.wait(" serves on ");
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let kernel = kernel.trim();
    println!("RESULT monorepo_setup 0 n kernel={kernel},commit={commit},load={}", load());

    let view = |uid: u32| hr_common::View { uid, gid: uid, ..*VIEW };
    // Four views of the one commit: each has its own nodes in the
    // kernel, so each is a fresh mount of it over the same store.
    let (first, second, third) = (view(1_000), view(2_000), view(3_000));
    let root = |view: hr_common::View| stack.mnt().join(view.to_string()).join(commit.to_string());
    let ensure = |view: hr_common::View| {
        let request = SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
            view,
            commit,
            root_tree: None,
            timeout_ms: 30_000,
        });
        stack.request_within(&request, Duration::from_secs(60))
    };

    // The trees. The server may still be ingesting the commit: a
    // resolve that says so is asked again.
    let began = Instant::now();
    let (net_requests, trees_fetched) = loop {
        match ensure(first) {
            Ok(SnapfsReply::Snapshot { net_requests, trees_fetched, .. }) => {
                break (net_requests, trees_fetched);
            }
            Ok(other) => panic!("not a snapshot reply: {other:?}"),
            Err(error) => {
                assert!(began.elapsed() < Duration::from_secs(900), "no snapshot: {error}");
                thread::sleep(Duration::from_millis(500));
            }
        }
    };
    let after_trees = stack.stats();
    println!(
        "RESULT monorepo_ensure_snapshot {net_requests} requests trees={trees_fetched},\
         tree_wire_bytes={},wait_ms={:.0},store_bytes={},load={}",
        after_trees.own["fetch.tree.wire_bytes"],
        ms(began.elapsed()),
        after_trees.gauges["store.bytes"],
        load()
    );
    assert!(net_requests <= 2);

    // find, fresh and warm, against the checkout.
    let (plain_find, expected) = timed(Command::new("find").arg(&plain).args([
        "-mindepth",
        "1",
        "-name",
        ".git",
        "-prune",
        "-o",
        "-print",
    ]));
    let before = stack.stats();
    let (fresh_find, found) = timed(Command::new("find").arg(root(first)).args(["-mindepth", "1"]));
    let after = stack.stats();
    assert_eq!(lines(&found), lines(&expected), "find lists what the checkout holds");
    let grew = added(&before, &after);
    println!(
        "RESULT monorepo_find_fresh {} requests entries={},lookup={},readdirplus={},getattr={},\
         ms={:.0},plain_ms={:.0},load={}",
        grew["snapfs.roundtrips"],
        lines(&found),
        grew.get("snapfs.req.lookup").copied().unwrap_or(0),
        grew.get("snapfs.req.readdirplus").copied().unwrap_or(0),
        grew.get("snapfs.req.getattr").copied().unwrap_or(0),
        ms(fresh_find),
        ms(plain_find),
        load()
    );
    // A tool repeated until two passes send equal counts: the count,
    // what it was made of, and the time of the last pass.
    let pass = |tool: &str, command: &mut Command| -> (u64, BTreeMap<String, u64>, Duration) {
        let mut passes: Vec<u64> = Vec::new();
        loop {
            let before = stack.stats();
            let (took, output) = timed(command);
            let grew = added(&before, &stack.stats());
            let sent = grew.get("snapfs.roundtrips").copied().unwrap_or(0);
            passes.push(sent);
            let made_of: Vec<String> = grew
                .iter()
                .filter(|(name, _)| name.starts_with("snapfs.req."))
                .map(|(name, count)| format!("{}={count}", name.trim_start_matches("snapfs.req.")))
                .collect();
            println!(
                "RESULT monorepo_{tool}_warm {sent} requests pass={},ms={:.0},lines={},made_of={},load={}",
                passes.len(),
                ms(took),
                lines(&output),
                made_of.join("+"),
                load()
            );
            let count = passes.len();
            if count >= 2 && passes[count - 2] == sent {
                return (sent, grew, took);
            }
            assert!(count < 8, "{tool} does not reach a fixed point: {passes:?}");
        }
    };
    let (warm_find, _, _) =
        pass("find", Command::new("find").arg(root(first)).args(["-mindepth", "1"]));
    assert!(warm_find <= 1, "B-WARM-DAEMON-ROUNDTRIPS: find sent {warm_find}");

    // rg over a fresh view with no blob on the node: every file is a
    // miss until the fetcher has moved the commit to a segment stream.
    ensure(second).unwrap();
    let rg = |root: PathBuf| {
        let mut command = Command::new("rg");
        command.args(["-j1", "-l", "TODO"]).arg(root);
        command
    };
    let (plain_rg, _) = timed(&mut rg(plain.clone()));
    let (plain_rg_again, plain_matches) = timed(&mut rg(plain.clone()));
    let before = stack.stats();
    let (cold_rg, matches) = timed(&mut rg(root(second)));
    let after = stack.stats();
    let grew = added(&before, &after);
    let get = |name: &str| grew.get(name).copied().unwrap_or(0);
    println!(
        "RESULT monorepo_rg_cold {} requests matches={},read={},lookup={},readdirplus={},\
         parked={},fetch_requests={},blob_batches={},segment_calls={},bulk_switches={},\
         blobs={},blob_wire_bytes={},segment_wire_bytes={},eio={},timeouts={},ms={:.0},load={}",
        get("snapfs.roundtrips"),
        lines(&matches),
        get("snapfs.req.read"),
        get("snapfs.req.lookup"),
        get("snapfs.req.readdirplus"),
        get("snapfs.miss.parked"),
        get("fetch.requests"),
        get("fetch.blob.batches"),
        get("fetch.segment.calls"),
        get("fetch.bulk_switches"),
        get("fetch.blob.count"),
        get("fetch.blob.wire_bytes"),
        get("fetch.segment.wire_bytes"),
        get("snapfs.reply.eio"),
        get("snapfs.miss.timeouts"),
        ms(cold_rg),
        load()
    );
    // Warm. Before it reads a file, rg asks every directory above the
    // one it searches for `.git`, `.jj` and three ignore files. Two of
    // those directories are the mount's own, the view directory and the
    // mount root, where an absent name is never cached (a commit may
    // appear): 8 lookups each, and nothing else, in a warm pass over
    // the commit's path in the mount.
    let (in_place, made_of, _) = pass("rg_in_namespace", &mut rg(root(second)));
    assert_eq!(made_of.get("snapfs.req.lookup").copied().unwrap_or(0), in_place, "{made_of:?}");
    assert!(in_place <= 16, "{made_of:?}");
    // The commit at a mount point of its own, as an overlay has it: the
    // directories above it are not the mount's, and rg sends nothing.
    let bound = Bound::mount(&root(second), &stack.dir.join("commit"));
    let (warm_rg, _, warm_rg_time) = pass("rg", &mut rg(bound.0.clone()));
    assert_eq!(warm_rg, 0, "B-WARM-DAEMON-ROUNDTRIPS: rg");

    // The background prefetch: whatever the crawl did not bring.
    let before = stack.stats();
    let began = Instant::now();
    let prefetched = stack
        .request_within(&SnapfsRequest::PrefetchBlobs { commit }, Duration::from_secs(1_800))
        .unwrap();
    let SnapfsReply::Prefetched { net_requests, blobs_fetched, wire_bytes } = prefetched else {
        panic!("not a prefetch reply");
    };
    let after = stack.stats();
    println!(
        "RESULT monorepo_prefetch {net_requests} requests blobs={blobs_fetched},wire_bytes={wire_bytes},\
         ms={:.0},store_bytes={},store_blobs={},load={}",
        ms(began.elapsed()),
        after.gauges["store.bytes"],
        after.gauges["store.blobs"],
        load()
    );
    assert!(!added(&before, &after).contains_key("snapfs.reply.eio"));

    // rg over a third fresh view, with every blob on the node.
    ensure(third).unwrap();
    let before = stack.stats();
    let (fresh_rg, fresh_matches) = timed(&mut rg(root(third)));
    let after = stack.stats();
    let grew = added(&before, &after);
    let get = |name: &str| grew.get(name).copied().unwrap_or(0);
    println!(
        "RESULT monorepo_rg_fresh {} requests matches={},read={},lookup={},readdirplus={},\
         parked={},fetch_requests={},ms={:.0},plain_first_ms={:.0},plain_warm_ms={:.0},\
         warm_ms={:.0},plain_matches={},load={}",
        get("snapfs.roundtrips"),
        lines(&fresh_matches),
        get("snapfs.req.read"),
        get("snapfs.req.lookup"),
        get("snapfs.req.readdirplus"),
        get("snapfs.miss.parked"),
        get("fetch.requests"),
        ms(fresh_rg),
        ms(plain_rg),
        ms(plain_rg_again),
        ms(warm_rg_time),
        lines(&plain_matches),
        load()
    );
    assert_eq!(get("snapfs.miss.parked"), 0, "every blob was on the node");
    assert_eq!(get("fetch.requests"), 0);
    assert_eq!(lines(&fresh_matches), lines(&matches), "both crawls find the same files");

    // The same over a fourth fresh view with rg's own thread count,
    // which is how B-FRESH-CRAWL states it: a time, as an indication.
    let fourth = view(4_000);
    ensure(fourth).unwrap();
    let threaded = |root: PathBuf| {
        let mut command = Command::new("rg");
        command.args(["-l", "TODO"]).arg(root);
        command
    };
    let (plain_threaded, _) = timed(&mut threaded(plain.clone()));
    let before = stack.stats();
    let (fresh_threaded, threaded_matches) = timed(&mut threaded(root(fourth)));
    let grew = added(&before, &stack.stats());
    println!(
        "RESULT monorepo_rg_fresh_threaded {} requests matches={},ms={:.0},plain_warm_ms={:.0},load={}",
        grew["snapfs.roundtrips"],
        lines(&threaded_matches),
        ms(fresh_threaded),
        ms(plain_threaded),
        load()
    );
    assert_eq!(lines(&threaded_matches), lines(&matches));

    // Every path against the checkout.
    let began = Instant::now();
    let compared = compare(&plain, &root(first), first);
    println!(
        "RESULT monorepo_tree_equal {} paths directories={},files={},links={},bytes={},ms={:.0},load={}",
        compared.directories - 1 + compared.files + compared.links,
        compared.directories,
        compared.files,
        compared.links,
        compared.bytes,
        ms(began.elapsed()),
        load()
    );
    let paths = compared.directories - 1 + compared.files + compared.links;
    assert_eq!(paths, lines(&expected) as u64);
    // The same files match in both trees, when rg reads the same set.
    let every = |root: &Path| {
        let mut command = Command::new("rg");
        command.args(["-j1", "-l", "--no-ignore", "--hidden", "--glob", "!/.git", "TODO"]);
        command.current_dir(root).arg(".");
        let (_, output) = timed(&mut command);
        let mut names: Vec<Vec<u8>> =
            output.split(|byte| *byte == b'\n').map(<[u8]>::to_vec).collect();
        names.sort();
        names
    };
    let matching = every(&root(first));
    assert!(matching == every(&plain), "rg finds other files in the mount than in the checkout");

    // After all of it, the warm passes are silent.
    let (warm_find, _, _) =
        pass("find", Command::new("find").arg(root(first)).args(["-mindepth", "1"]));
    let (warm_rg, _, _) = pass("rg", &mut rg(bound.0.clone()));
    assert!(warm_find <= 1, "B-WARM-DAEMON-ROUNDTRIPS: find sent {warm_find}");
    assert_eq!(warm_rg, 0, "B-WARM-DAEMON-ROUNDTRIPS: rg");
    drop(bound);

    let stats = stack.stats();
    println!(
        "RESULT monorepo_totals {} requests rg_matches_every_file={},fetch_requests={},eio={},\
         miss_timeouts={},nodes={},node_table_bytes={},store_bytes={},store_trees={},\
         store_blobs={},holder_parked={},holder_expired={},load={}",
        stats.own["snapfs.roundtrips"],
        matching.len(),
        stats.own["fetch.requests"],
        stats.own["snapfs.reply.eio"],
        stats.own["snapfs.miss.timeouts"],
        stats.gauges["snapfs.nodes"],
        stats.gauges["snapfs.nodes.table_bytes"],
        stats.gauges["store.bytes"],
        stats.gauges["store.trees"],
        stats.gauges["store.blobs"],
        stats.holder["holder.parked"],
        stats.holder["holder.expired"],
        load()
    );
    assert_eq!(stats.own["snapfs.reply.eio"], 0);
    assert_eq!(stats.own["snapfs.miss.timeouts"], 0);

    // A planned stop: SIGTERM is a drain.
    signal("-TERM", stack.last());
    assert!(wait_exit("snapfs", stack.last()).success());
    stack.close();
}
