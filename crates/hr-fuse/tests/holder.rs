//! The real `hr-holder` binary on a real mount, with a stand-in snapfs
//! that is a child process: handover, a kill with requests parked on
//! two descriptors, the holder alone, the bound, a clean stop, and a new
//! holder after a dead one. Needs Linux, root and `/dev/fuse`; elsewhere
//! each test prints `SKIPPED` and returns.
//!
//! The stand-in is this test binary, started again with
//! `--exact stand_in_snapfs` and three environment variables. It takes
//! the session as `hr_snapfs::daemon` will (attach, map the node table,
//! write the resend notification, send `Serving`), serves the test file
//! system of `support` with one thread per descriptor, and writes what
//! it sees to a log the test reads.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use hr_fuse::abi;
use hr_fuse::holder::{PacketKind, RequestAge, decode_counters, encode_ages, packet, split_packet};
use hr_fuse::linux;
use hr_fuse::transport::Transport;

use support::{EXPIRE, HELLO, Mode, NAMED, PARKED, TestFs};

const DEADLINE: Duration = Duration::from_secs(30);
const QUIET: Duration = Duration::from_millis(300);
const RESERVE: u64 = 1 << 20;

/// What a draining stand-in tells the holder its parked READ has waited.
const DRAINED_AGE_MS: u32 = 9_000;

fn skip() -> bool {
    if support::privileged() {
        return false;
    }
    println!("SKIPPED: needs root and /dev/fuse; run it on the Linux VM as root");
    true
}

/// The entry point of the stand-in snapfs. In an ordinary test run the
/// variables are not set and this does nothing.
#[test]
fn stand_in_snapfs() {
    let (Ok(socket), Ok(log), Ok(mode)) = (
        std::env::var("HR_FUSE_TEST_SOCK"),
        std::env::var("HR_FUSE_TEST_LOG"),
        std::env::var("HR_FUSE_TEST_MODE"),
    ) else {
        return;
    };
    let log = Arc::new(Log(PathBuf::from(log)));
    let attached = match linux::attach(Path::new(&socket)) {
        Ok(attached) => attached,
        Err(error) => {
            log.line(&format!("FAILED attach: {error}"));
            return;
        }
    };
    let ages: Vec<String> =
        attached.batch.ages.iter().map(|age| format!("{:#x}", age.key)).collect();
    log.line(&format!(
        "ATTACHED session={:016x} threads={} minor={} forgets={} ages={}",
        attached.handover.session,
        attached.handover.threads,
        attached.handover.negotiated.minor,
        attached.batch.forgets.len(),
        ages.join(",")
    ));

    // The node table: what an earlier process wrote is there, at the
    // size it grew the memfd to; this one doubles it and leaves its mark.
    let table =
        linux::map_node_memfd(&attached.node_table, attached.handover.node_table_reserve).unwrap();
    let words = table.words().len();
    let marker = table.words().get(100).map_or(0, |word| word.load(Ordering::Acquire));
    log.line(&format!("MEMFD words={words} marker={marker}"));
    table.grow(words.max(512) * 2).unwrap();
    table.words()[100].store(words as u64 + 1, Ordering::Release);

    // Take the session: ask every unanswered request back, then say so.
    attached.descriptors[0].send(&[&abi::resend_notification()]).unwrap();
    linux::send_packet(&attached.connection, &packet(PacketKind::Serving, &[]), &[]).unwrap();
    linux::send_packet(&attached.connection, &packet(PacketKind::Counters, &[]), &[]).unwrap();
    let mut reply = Vec::new();
    linux::recv_packet(&attached.connection, &mut reply).unwrap();
    let (kind, body) = split_packet(&reply).unwrap();
    assert_eq!(kind, Some(PacketKind::Counters));
    for (name, value) in decode_counters(body).unwrap() {
        if name.starts_with("holder.") {
            log.line(&format!("COUNTER {name}={value}"));
        }
    }

    let fs = Arc::new(TestFs::new(if mode == "serve" { Mode::Serve } else { Mode::Park }));
    let descriptors = Arc::new(attached.descriptors);
    let (parked, parked_reads) = mpsc::channel();
    let servers: Vec<_> = (0..descriptors.len())
        .map(|index| {
            let (fs, descriptors, log) =
                (Arc::clone(&fs), Arc::clone(&descriptors), Arc::clone(&log));
            let parked = parked.clone();
            thread::spawn(move || {
                support::serve(&fs, &descriptors[index], index, &|line| {
                    log.line(&line);
                    if line.starts_with("PARKED READ") {
                        let _ = parked.send(hex(field(&line, "unique")));
                    }
                });
            })
        })
        .collect();
    log.line("SERVING");
    if mode == "drain" {
        // A planned restart with a READ unanswered: tell the holder that
        // the READ has waited for DRAINED_AGE already, announce the
        // restart and go. Nothing is written to the kernel.
        let unique = parked_reads.recv().unwrap();
        let age = RequestAge { key: abi::request_key(unique), age_ms: DRAINED_AGE_MS };
        let ages = packet(PacketKind::Ages, &encode_ages(&[age]));
        linux::send_packet(&attached.connection, &ages, &[]).unwrap();
        linux::send_packet(&attached.connection, &packet(PacketKind::Release, &[]), &[]).unwrap();
        log.line("DRAINED");
        std::process::exit(0);
    }
    // Each thread ends when the session is gone; a thread that parked a
    // request never ends, and the test kills the process.
    for server in servers {
        server.join().unwrap();
    }
    log.line("ENDED");
}

/// A log file: one line per event, appended and flushed at once.
struct Log(PathBuf);

impl Log {
    fn line(&self, line: &str) {
        // One write per line: threads that log at the same moment must
        // not interleave.
        let mut file = File::options().create(true).append(true).open(&self.0).unwrap();
        file.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    fn lines(&self) -> Vec<String> {
        fs::read_to_string(&self.0).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    /// The first line that starts with `prefix`, waiting for it.
    fn wait(&self, prefix: &str) -> String {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Some(line) = self.lines().into_iter().find(|line| line.starts_with(prefix)) {
                return line;
            }
            assert!(
                Instant::now() < deadline,
                "no {prefix:?} in {}: {:?}",
                self.0.display(),
                self.lines()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// The value of `key=` in a log line.
fn field<'a>(line: &'a str, key: &str) -> &'a str {
    let start = line.find(&format!("{key}=")).unwrap_or_else(|| panic!("no {key} in {line}"))
        + key.len()
        + 1;
    line[start..].split(' ').next().unwrap()
}

fn hex(text: &str) -> u64 {
    u64::from_str_radix(text.trim_start_matches("0x"), 16).unwrap()
}

fn signal(name: &str, child: &Child) {
    assert!(Command::new("kill").args([name, &child.id().to_string()]).status().unwrap().success());
}

fn wait(what: &str, child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "{what} did not exit");
        thread::sleep(Duration::from_millis(10));
    }
}

fn start<T: Send + 'static>(op: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (done, result) = mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(op());
    });
    result
}

fn finish<T>(what: &str, result: &mpsc::Receiver<T>) -> T {
    result.recv_timeout(DEADLINE).unwrap_or_else(|_| panic!("{what} did not finish"))
}

/// Read a file through the mount, with the deadline.
fn read(path: PathBuf) -> std::io::Result<Vec<u8>> {
    finish(&format!("read {}", path.display()), &start(move || fs::read(path)))
}

fn mounts_at(mountpoint: &Path) -> usize {
    let text = fs::read_to_string("/proc/self/mountinfo").unwrap();
    text.lines()
        .filter(|line| line.split(' ').nth(4).is_some_and(|at| Path::new(at) == mountpoint))
        .count()
}

/// A holder, its stand-in snapfs processes and their scratch directory.
/// Everything is killed, unmounted and removed when it is dropped.
struct Stack {
    dir: PathBuf,
    run: PathBuf,
    park_timeout_ms: u32,
    holder: Option<Child>,
    holder_log: Log,
    servers: Vec<(Child, Arc<Log>)>,
}

impl Stack {
    fn start(name: &str, park_timeout_ms: u32) -> Stack {
        let dir = support::scratch(name);
        let mut stack = Stack {
            run: dir.join("run"),
            holder_log: Log(dir.join("holder.log")),
            dir,
            park_timeout_ms,
            holder: None,
            servers: Vec::new(),
        };
        stack.start_holder();
        stack
    }

    fn holder_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hr-holder"));
        command
            .arg("--run-dir")
            .arg(&self.run)
            .args(["--threads", "3", "--max-background", "256", "--congestion-threshold", "192"])
            .args(["--park-timeout-ms", &self.park_timeout_ms.to_string()])
            .args(["--node-table-reserve", &RESERVE.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        command
    }

    fn start_holder(&mut self) {
        let started =
            self.holder_log.lines().iter().filter(|line| line.contains(" listens on ")).count();
        let log = File::options().create(true).append(true).open(&self.holder_log.0).unwrap();
        let mut holder = self.holder_command().stderr(log).spawn().unwrap();
        let deadline = Instant::now() + DEADLINE;
        while self.holder_log.lines().iter().filter(|line| line.contains(" listens on ")).count()
            == started
        {
            let exited = holder.try_wait().unwrap();
            assert!(exited.is_none(), "hr-holder exited: {exited:?} {:?}", self.holder_log.lines());
            assert!(Instant::now() < deadline, "hr-holder did not start");
            thread::sleep(Duration::from_millis(10));
        }
        self.holder = Some(holder);
    }

    fn mnt(&self) -> PathBuf {
        self.run.join("snap")
    }

    fn socket(&self) -> PathBuf {
        self.run.join("holder.sock")
    }

    /// Start a stand-in snapfs and wait until it serves.
    fn server(&mut self, mode: &str) -> Arc<Log> {
        let log = Arc::new(Log(self.dir.join(format!("snapfs-{}.log", self.servers.len()))));
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "stand_in_snapfs", "--test-threads=1"])
            .env("HR_FUSE_TEST_SOCK", self.socket())
            .env("HR_FUSE_TEST_LOG", &log.0)
            .env("HR_FUSE_TEST_MODE", mode)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.servers.push((child, Arc::clone(&log)));
        log.wait("SERVING");
        log
    }

    /// Kill the newest stand-in snapfs and wait until the holder reads.
    fn kill_server(&mut self) {
        let resends = self.resends();
        let (child, _) = self.servers.last_mut().unwrap();
        child.kill().unwrap();
        wait("the stand-in snapfs", child);
        let deadline = Instant::now() + DEADLINE;
        while self.resends() == resends {
            assert!(
                Instant::now() < deadline,
                "the holder did not notice: {:?}",
                self.holder_log.lines()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn resends(&self) -> usize {
        self.holder_log
            .lines()
            .iter()
            .filter(|line| line.contains("wrote the resend notification"))
            .count()
    }

    /// Stop the holder with SIGTERM and check that it left nothing.
    fn stop_holder(&mut self) {
        let mut holder = self.holder.take().unwrap();
        signal("-TERM", &holder);
        let status = wait("hr-holder", &mut holder);
        assert!(status.success(), "{status:?} {:?}", self.holder_log.lines());
        assert_eq!(mounts_at(&self.mnt()), 0, "the mount is gone");
        assert!(!self.socket().exists(), "the socket is gone");
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        for (child, _) in &mut self.servers {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(mut holder) = self.holder.take() {
            let _ = holder.kill();
            let _ = holder.wait();
        }
        while linux::unmount(&self.mnt(), true).is_ok_and(|unmounted| unmounted) {}
        if std::thread::panicking() {
            println!("holder log: {:#?}", self.holder_log.lines());
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_snapfs_is_killed_with_a_read_and_a_lookup_parked_and_the_next_one_answers_both() {
    if skip() {
        return;
    }
    // A bound far above what a loaded VM needs to start a process.
    let mut stack = Stack::start("restart", 60_000);
    assert_eq!(mounts_at(&stack.mnt()), 1);
    let mnt = stack.mnt();

    let first = stack.server("park");
    let attached = first.wait("ATTACHED");
    assert_eq!(
        (field(&attached, "threads"), field(&attached, "forgets"), field(&attached, "ages")),
        ("3", "0", "")
    );
    assert_eq!(first.wait("MEMFD"), "MEMFD words=0 marker=0");
    assert_eq!(read(mnt.join("hello.txt")).unwrap(), HELLO);

    // One snapfs at a time.
    let refused = linux::attach(&stack.socket()).unwrap_err().to_string();
    assert!(refused.contains("another snapfs is attached"), "{refused}");

    // A READ and a LOOKUP that the snapfs reads and never answers. The
    // thread that reads one stops reading, so they are in flight on two
    // descriptors.
    let parked_read = start({
        let path = mnt.join("parked.txt");
        move || fs::read(path)
    });
    let read_line = first.wait("PARKED READ");
    let parked_lookup = start({
        let path = mnt.join("parked-name");
        move || fs::read(path)
    });
    let lookup_line = first.wait("PARKED LOOKUP");
    assert_ne!(field(&read_line, "descriptor"), field(&lookup_line, "descriptor"));
    let mut parked = [hex(field(&read_line, "unique")), hex(field(&lookup_line, "unique"))];
    parked.sort_unstable();

    // Kill it. The callers stay blocked, not failed: the holder kept
    // every descriptor, asked the requests back and holds them.
    let killed = Instant::now();
    stack.kill_server();
    thread::sleep(QUIET);
    assert!(parked_read.try_recv().is_err() && parked_lookup.try_recv().is_err());
    // What the kernel has cached needs no snapfs.
    assert_eq!(read(mnt.join("hello.txt")).unwrap(), HELLO);

    // The next snapfs is told how long both have waited, maps the same
    // node table, and reads both again with the resend bit.
    let second = stack.server("serve");
    let attached = second.wait("ATTACHED");
    let mut ages: Vec<u64> = field(&attached, "ages").split(',').map(hex).collect();
    ages.sort_unstable();
    assert_eq!(ages, parked, "{attached}");
    assert_eq!(second.wait("MEMFD"), "MEMFD words=1024 marker=1");
    assert_eq!(finish("the parked READ", &parked_read).unwrap(), PARKED);
    assert_eq!(finish("the parked LOOKUP", &parked_lookup).unwrap(), NAMED);
    println!(
        "RESTART both parked requests answered {:?} after the kill, {QUIET:?} of it a pause of \
         the test and the rest the start of the next process",
        killed.elapsed()
    );
    let mut resent: Vec<u64> = second
        .lines()
        .iter()
        .filter(|line| line.starts_with("RESENT"))
        .map(|line| hex(field(line, "unique")))
        .collect();
    resent.sort_unstable();
    assert_eq!(
        resent,
        parked.map(|key| key | abi::UNIQUE_RESEND),
        "{:#?} {:#?}",
        first.lines(),
        second.lines()
    );
    assert!(second.lines().iter().all(|line| !line.starts_with("FAILED")), "{:?}", second.lines());

    // The holder's own account, as the second snapfs read it.
    let counter = |name: &str| -> u64 {
        field(&second.wait(&format!("COUNTER {name}=")), name).parse().unwrap()
    };
    assert_eq!((counter("holder.handovers"), counter("holder.resends")), (2, 1));
    assert_eq!((counter("holder.parked"), counter("holder.expired")), (2, 0));
    println!(
        "KERNEL-FACT a snapfs killed with a READ and a LOOKUP in flight on two descriptors: the \
         callers stayed blocked, the holder's resend returned both, the next snapfs answered both"
    );

    // A third snapfs finds the table as the second left it.
    stack.kill_server();
    let third = stack.server("serve");
    assert_eq!(third.wait("MEMFD"), "MEMFD words=2048 marker=1025");
    assert_eq!(read(mnt.join("dir/a.txt")).unwrap(), b"a\n");
    stack.kill_server();
    stack.stop_holder();
}

#[test]
fn the_holder_alone_answers_ioctl_and_statfs_and_fails_the_rest_at_the_bound() {
    if skip() {
        return;
    }
    const BOUND: Duration = Duration::from_millis(1500);
    let mut stack = Stack::start("alone", 1500);
    let mnt = stack.mnt();
    stack.server("serve");
    // Two handles, read through and not closed while the snapfs lives:
    // the session has then never seen a FLUSH. One stays open, so that a
    // cache drop by a neighbour on the shared VM cannot take the name
    // away while the holder is alone.
    let (pinned, closed) = finish(
        "open hello.txt",
        &start({
            let path = mnt.join("hello.txt");
            move || {
                let handles = (File::open(&path).unwrap(), File::open(&path).unwrap());
                let mut content = Vec::new();
                (&handles.0).read_to_end(&mut content).unwrap();
                assert_eq!(content, HELLO);
                handles
            }
        }),
    );
    stack.kill_server();

    // FLUSH, sent at the first close of the session: the holder answers
    // it at once. Parked, the close would take the whole bound, and so
    // would the exec of any child process that holds a copy of the file.
    let begun = Instant::now();
    finish("close hello.txt", &start(move || drop(closed)));
    assert!(begun.elapsed() < BOUND, "the close waited {:?}", begun.elapsed());

    // STATFS: the holder's constants.
    let statfs = Command::new("stat").args(["-f", "-c", "%S %l"]).arg(&mnt).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&statfs.stdout).trim(), "4096 255", "{statfs:?}");
    // IOCTL, the copy-up probe of overlayfs: ENOTTY.
    match Command::new("lsattr").arg(mnt.join("hello.txt")).output() {
        Ok(lsattr) => {
            let said = String::from_utf8_lossy(&lsattr.stderr);
            // The holder answers ENOTTY; since Linux 6.17 the caller of a
            // file attribute ioctl sees that as EOPNOTSUPP.
            assert!(!lsattr.status.success(), "{lsattr:?}");
            assert!(
                said.contains("Inappropriate ioctl") || said.contains("not supported"),
                "{lsattr:?}"
            );
            println!(
                "KERNEL-FACT a file attribute ioctl answered ENOTTY by the holder: {}",
                said.trim()
            );
        }
        // An unprivileged user namespace container without e2fsprogs: in its user namespace of one
        // identity the same ioctl that lsattr sends is sent from here.
        // Anywhere else a missing lsattr fails the test, as it always
        // did.
        Err(error)
            if error.kind() == ErrorKind::NotFound
                && *hr_common::IdMap::of_process() == hr_common::IdMap::one(0, 0) =>
        {
            let error = file_attribute_ioctl(&mnt.join("hello.txt")).unwrap_err();
            assert!(
                matches!(error.raw_os_error(), Some(libc::ENOTTY | libc::EOPNOTSUPP)),
                "{error}"
            );
            println!(
                "KERNEL-FACT a file attribute ioctl answered ENOTTY by the holder: {error} \
                 (no lsattr here: FS_IOC_GETFLAGS sent by the test)"
            );
        }
        Err(error) => panic!("lsattr did not start: {error}"),
    }

    drop(pinned);

    // A name the kernel has not seen: EIO one park timeout after the
    // holder read it. Twice: the failure is not cached.
    for attempt in 0..2 {
        let begun = Instant::now();
        let error = read(mnt.join("expire.txt")).unwrap_err();
        let took = begun.elapsed();
        assert_eq!(error.raw_os_error(), Some(abi::Errno::EIO.0), "{error}");
        assert!(
            took >= BOUND && took < BOUND + Duration::from_secs(10),
            "attempt {attempt}: {took:?}"
        );
        println!("holder alone: EIO after {took:?} at a bound of {BOUND:?}");
    }

    // The next snapfs serves the same name, and reads the holder's
    // account: two requests failed at the bound; STATFS, IOCTL and FLUSH
    // answered.
    let second = stack.server("serve");
    assert_eq!(read(mnt.join("expire.txt")).unwrap(), EXPIRE);
    let counter = |name: &str| -> u64 {
        field(&second.wait(&format!("COUNTER {name}=")), name).parse().unwrap()
    };
    assert_eq!((counter("holder.expired"), counter("holder.parked")), (2, 2));
    assert_eq!(counter("holder.resends"), 1);
    // STATFS and IOCTL, and FLUSH as often as the kernel sent it. That
    // is once, at the first close of the session, unless a second close
    // ran before the first answer, or unless the first close reached the
    // snapfs: a child process that another test of this binary starts
    // holds a copy of every open file until its exec, which closes it.
    let answered = counter("holder.answered");
    assert!(answered >= 2, "{answered}");
    assert_eq!(field(&second.wait("ATTACHED"), "ages"), "");

    // Stop the holder under a serving snapfs: the mount goes, and the
    // snapfs threads see the session end.
    stack.stop_holder();
    second.wait("ENDED");
    let (child, _) = stack.servers.last_mut().unwrap();
    assert!(wait("the stand-in snapfs", child).success());
    assert_eq!(read(mnt.join("hello.txt")).unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn a_new_holder_replaces_the_mount_of_a_dead_one_and_a_second_one_is_refused() {
    if skip() {
        return;
    }
    let mut stack = Stack::start("dead", 5000);
    let mnt = stack.mnt();

    // A second holder for the same run directory is refused and touches
    // nothing.
    let second = stack.holder_command().stderr(Stdio::piped()).output().unwrap();
    assert_eq!(second.status.code(), Some(6), "{second:?}");
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("another hr-holder holds"),
        "{second:?}"
    );
    assert_eq!(mounts_at(&mnt), 1);
    stack.server("serve");
    assert_eq!(read(mnt.join("hello.txt")).unwrap(), HELLO);
    stack.kill_server();

    // Kill the holder: the session is lost and the mount stays, dead.
    let mut holder = stack.holder.take().unwrap();
    holder.kill().unwrap();
    wait("hr-holder", &mut holder);
    let lost = finish(
        "a first touch on a dead mount",
        &start({
            let unseen = mnt.join("f77");
            move || fs::symlink_metadata(unseen).unwrap_err()
        }),
    );
    println!("KERNEL-FACT after the holder is killed its mount stays; a first touch fails: {lost}");
    assert_eq!((mounts_at(&mnt), lost.raw_os_error()), (1, Some(107)), "ENOTCONN");

    // A new holder detaches it and mounts a new session in its place.
    stack.start_holder();
    assert_eq!(mounts_at(&mnt), 1);
    let log = stack.holder_log.lines();
    assert!(
        log.iter().any(|line| line.contains("detached the mount of a dead session")),
        "{log:?}"
    );
    let sessions: Vec<&str> = log
        .iter()
        .filter(|line| line.contains(" listens on "))
        .map(|line| line.split(' ').nth(2).unwrap())
        .collect();
    assert_eq!(sessions.len(), 2);
    assert_ne!(sessions[0], sessions[1], "a new session has a new generation");
    let server = stack.server("serve");
    assert_eq!(field(&server.wait("ATTACHED"), "session"), sessions[1]);
    // A new session has a new node table.
    assert_eq!(server.wait("MEMFD"), "MEMFD words=0 marker=0");
    assert_eq!(read(mnt.join("hello.txt")).unwrap(), HELLO);
    stack.kill_server();
    stack.stop_holder();
}

#[test]
fn a_drained_snapfs_hands_the_age_of_its_read_to_the_holder() {
    if skip() {
        return;
    }
    // The bound is 10 s and the draining snapfs says its READ has waited
    // 9 s: the holder must fail it about 1 s after the drain. The kernel
    // then asks the page once more (`tests/kernel_facts.rs`), which the
    // holder sees for the first time and holds for the whole bound: the
    // reader fails after 11 s. Had the age not crossed, after 20 s.
    const BOUND: Duration = Duration::from_secs(10);
    let mut stack = Stack::start("drain", 10_000);
    let mnt = stack.mnt();
    let draining = stack.server("drain");
    let begun = Instant::now();
    let error = read(mnt.join("parked.txt")).unwrap_err();
    let took = begun.elapsed();
    draining.wait("DRAINED");
    assert_eq!(error.raw_os_error(), Some(abi::Errno::EIO.0), "{error}");
    let left = BOUND - Duration::from_millis(u64::from(DRAINED_AGE_MS));
    assert!(took >= left + BOUND && took < 2 * BOUND - Duration::from_secs(2), "{took:?}");
    println!("holder after a drain: EIO after {took:?}; {left:?} of the first bound were left");
    let log = stack.holder_log.lines();
    assert!(log.iter().any(|line| line.contains("announced a planned restart")), "{log:?}");

    let (child, _) = stack.servers.last_mut().unwrap();
    assert!(wait("the draining stand-in", child).success());
    let next = stack.server("serve");
    let counter = |name: &str| -> u64 {
        field(&next.wait(&format!("COUNTER {name}=")), name).parse().unwrap()
    };
    // The READ twice, and nothing else: the close of the failed file
    // was answered, not parked.
    assert_eq!((counter("holder.expired"), counter("holder.parked")), (2, 2));
    assert_eq!(read(mnt.join("parked.txt")).unwrap(), PARKED);
    stack.kill_server();
    stack.stop_holder();
}

#[test]
fn a_holder_whose_mount_is_unmounted_under_it_exits_and_says_so() {
    if skip() {
        return;
    }
    let mut stack = Stack::start("gone", 5000);
    assert!(linux::unmount(&stack.mnt(), false).unwrap());
    let mut holder = stack.holder.take().unwrap();
    let status = wait("hr-holder", &mut holder);
    let log = stack.holder_log.lines();
    assert_eq!(status.code(), Some(6), "{log:?}");
    assert!(log.iter().any(|line| line.contains("the FUSE session is gone")), "{log:?}");
    assert!(!stack.socket().exists() && mounts_at(&stack.mnt()) == 0);
    // The run directory is free again.
    stack.start_holder();
    stack.stop_holder();
}

/// `FS_IOC_GETFLAGS` on a file: the file attribute ioctl that `lsattr`
/// sends, and the one overlayfs sends at a copy-up.
#[allow(unsafe_code)]
fn file_attribute_ioctl(path: &Path) -> std::io::Result<libc::c_long> {
    use std::os::fd::AsRawFd;
    let file = File::open(path)?;
    let mut flags: libc::c_long = 0;
    // SAFETY: `file` is an open descriptor for the length of the call,
    // and `flags` is a valid place for the one `long` this ioctl writes.
    let status = unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &raw mut flags) };
    if status == 0 { Ok(flags) } else { Err(std::io::Error::last_os_error()) }
}
