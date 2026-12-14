//! The kernel facts the session design rests on, each as a test on a real
//! mount (R-ENG-KERNEL-FACTS-ARE-VERIFIED). They need Linux, root and
//! `/dev/fuse`; elsewhere each prints `SKIPPED` and returns. Lines that
//! start with `KERNEL-FACT` are the record: run with `--nocapture`.
//!
//! The mount is served by threads of the test process, or by the test
//! itself where a test decides which descriptor reads and answers. Every
//! call into the mount runs in a thread of its own with a deadline, so
//! that a wrong assumption fails a test and never hangs it.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use hr_fuse::abi::{self, Errno, InHeader, Opcode, OutHeader, init_flags};
use hr_fuse::linux::{self, DevFuse, Session};
use hr_fuse::session::{C5, InitRequest, negotiate};
use hr_fuse::transport::{Transport, TransportError};

use support::{Action, HELLO, Mode, TestFs, lookup_name, negative_entry};

/// How long any one step may take before the test fails.
const DEADLINE: Duration = Duration::from_secs(30);

/// A quiet interval: long enough for the kernel to deliver something it
/// was going to deliver.
const QUIET: Duration = Duration::from_millis(300);

fn skip() -> bool {
    if support::privileged() {
        return false;
    }
    println!("SKIPPED: needs root and /dev/fuse; run it on the Linux VM as root");
    true
}

/// Run `op` in a thread; the result arrives on the channel.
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

/// The error kind of a `stat` that must fail.
fn stat_error(path: PathBuf) -> mpsc::Receiver<std::io::Error> {
    start(move || fs::symlink_metadata(path).expect_err("the name does not exist"))
}

/// A mounted session, unmounted and removed when dropped.
struct Mounted {
    dir: PathBuf,
    mnt: PathBuf,
    session: Arc<Session>,
    servers: Vec<thread::JoinHandle<()>>,
}

impl Mounted {
    fn open(name: &str, c5: &C5) -> Mounted {
        let dir = support::scratch(name);
        let mnt = dir.join("mnt");
        fs::create_dir(&mnt).unwrap();
        let session = Arc::new(linux::open_session(&mnt, c5).unwrap());
        Mounted { dir, mnt, session, servers: Vec::new() }
    }

    /// Serve every descriptor with a thread.
    fn serve(&mut self, fs: &Arc<TestFs>) {
        for index in 0..self.session.descriptors.len() {
            let (session, fs) = (Arc::clone(&self.session), Arc::clone(fs));
            self.servers.push(thread::spawn(move || {
                let failed = |line: String| println!("server: {line}");
                support::serve(&fs, &session.descriptors[index], index, &failed);
            }));
        }
    }

    fn descriptor(&self, index: usize) -> &DevFuse {
        &self.session.descriptors[index]
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if linux::unmount(&self.mnt, false).is_ok() {
            // The session is gone: every server thread sees it and ends.
            for server in self.servers.drain(..) {
                let _ = server.join();
            }
        } else {
            let _ = linux::unmount(&self.mnt, true);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The next request on `descriptor`, or `None` when none arrives.
fn next(descriptor: &DevFuse, within: Duration) -> Option<Vec<u8>> {
    let ready = linux::poll_readable(&[descriptor.fd()], Some(within)).unwrap();
    if !ready[0] {
        return None;
    }
    let mut buffer = vec![0u8; abi::MIN_READ_BUFFER];
    let len = descriptor.recv(&mut buffer).unwrap();
    buffer.truncate(len);
    Some(buffer)
}

/// Read from `descriptor` until the LOOKUP of `name` arrives and return
/// it unanswered. Anything else that arrives first (the GETATTR of the
/// root, a FORGET) is answered as the test file system would.
fn take_lookup(descriptor: &DevFuse, name: &str) -> Vec<u8> {
    let fs = TestFs::new(Mode::Serve);
    let deadline = Instant::now() + DEADLINE;
    while Instant::now() < deadline {
        let Some(request) = next(descriptor, Duration::from_secs(1)) else { continue };
        let header = InHeader::parse(&request).unwrap();
        if header.opcode == Opcode::Lookup && lookup_name(&request) == name.as_bytes() {
            return request;
        }
        if let Action::Reply(reply) = fs.handle(&request) {
            descriptor.send(&[&reply]).unwrap();
        }
    }
    panic!("the LOOKUP of {name} did not arrive");
}

fn unique(request: &[u8]) -> u64 {
    InHeader::parse(request).unwrap().unique
}

/// The line of `/proc/self/mountinfo` for a mount point, as its fields.
fn mountinfo(mountpoint: &Path) -> Option<Vec<String>> {
    let text = fs::read_to_string("/proc/self/mountinfo").unwrap();
    text.lines()
        .map(|line| line.split(' ').map(str::to_owned).collect::<Vec<_>>())
        .find(|fields| fields.get(4).is_some_and(|at| Path::new(at) == mountpoint))
}

fn kernel_release() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease").unwrap().trim().to_owned()
}

#[test]
fn init_offers_what_c5_requires_and_the_kernel_applies_the_reply() {
    if skip() {
        return;
    }
    let dir = support::scratch("init");
    let mnt = dir.join("mnt");
    fs::create_dir(&mnt).unwrap();
    let c5 = C5::new(3, 256, 192);
    // The steps of `linux::open_session`, by hand, to see the request.
    let first = DevFuse::new(linux::mount(&mnt, &c5).unwrap());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let request = next(&first, DEADLINE).expect("INIT is queued by the mount");
        let hex: String = request.iter().map(|byte| format!("{byte:02x}")).collect();
        println!("KERNEL-FACT {} INIT request ({} bytes): {hex}", kernel_release(), request.len());
        let offered = InitRequest::parse(&request).unwrap();
        println!(
            "KERNEL-FACT INIT: protocol {}.{}, max_readahead {}, offered flags {:#x}",
            offered.major, offered.minor, offered.max_readahead, offered.flags
        );
        println!("KERNEL-FACT INIT offered: {}", init_flags::names(offered.flags).join(" "));
        assert_eq!(request.len(), abi::IN_HEADER_LEN + abi::INIT_IN_LEN);
        assert_eq!(offered.major, abi::KERNEL_VERSION);
        assert!(offered.minor >= abi::MIN_MINOR_VERSION);
        assert_eq!(init_flags::REQUIRED & !offered.flags, 0, "a required flag is not offered");
        assert_eq!(c5.want_flags & !offered.flags, 0, "an optional c5 flag is not offered");

        let (negotiated, reply) = negotiate(&request, &c5).unwrap();
        first.send(&[&reply]).unwrap();
        println!(
            "KERNEL-FACT INIT in effect: {:#x} = {}",
            negotiated.flags,
            init_flags::names(negotiated.flags).join(" ")
        );
        // A second reply to INIT finds nothing in flight.
        assert!(matches!(first.send(&[&reply]), Err(TransportError::NotInFlight)));

        // What the kernel made of the mount call and of the reply.
        let fields = mountinfo(&mnt).expect("the mount is in the mount table");
        let line = fields.join(" ");
        println!("KERNEL-FACT mountinfo: {line}");
        assert!(fields[5].contains("ro") && fields[5].contains("nosuid"), "{line}");
        assert!(fields[5].contains("nodev"), "{line}");
        let separator = fields.iter().position(|field| field == "-").unwrap();
        assert_eq!(
            (fields[separator + 1].as_str(), fields[separator + 2].as_str()),
            ("fuse.snapfs", "snapfs")
        );
        let options = &fields[separator + 3];
        for option in ["user_id=0", "group_id=0", "default_permissions", "max_read=1048576"] {
            assert!(options.split(',').any(|found| found == option), "{option} in {line}");
        }
        assert!(!options.contains("allow_other"), "{line}");

        let minor = fields[2].split(':').nth(1).unwrap();
        let connection = PathBuf::from(format!("/sys/fs/fuse/connections/{minor}"));
        // The limits of a connection are files of fusectl. A user
        // namespace of one identity (an unprivileged user namespace) cannot mount that file
        // system: where it is not mounted there, this part says so.
        // Anywhere else its absence fails the test below, as it always
        // did.
        let fusectl = fs::read_to_string("/proc/self/mountinfo")
            .unwrap()
            .lines()
            .any(|line| line.contains(" - fusectl "));
        if !fusectl && *hr_common::IdMap::of_process() == hr_common::IdMap::one(0, 0) {
            println!(
                "SKIPPED: the limits of connection {minor} need fusectl mounted at \
                 /sys/fs/fuse/connections, which a user namespace of one identity cannot \
                 mount; it runs on the privileged rig"
            );
            return;
        }
        let limit =
            |name: &str| fs::read_to_string(connection.join(name)).unwrap().trim().to_owned();
        println!(
            "KERNEL-FACT connection {minor}: max_background {}, congestion_threshold {}",
            limit("max_background"),
            limit("congestion_threshold")
        );
        assert_eq!(
            (limit("max_background").as_str(), limit("congestion_threshold").as_str()),
            ("256", "192")
        );
    }));
    let _ = linux::unmount(&mnt, true);
    drop(first);
    let _ = fs::remove_dir_all(&dir);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// What a fixed sequence of calls into the mount costs in requests.
#[derive(Debug, PartialEq, Eq)]
struct Observed {
    lookup_first: u64,
    lookup_repeat: u64,
    negative_first: u64,
    negative_repeat: u64,
    getattr: u64,
    statx: u64,
    flush: u64,
    open_first: u64,
    open_later: u64,
    read_first: u64,
    read_repeat: u64,
    release: u64,
    opendir_first: u64,
    opendir_later: u64,
    readdirplus: u64,
    readdir: u64,
    listing_repeat: u64,
    lookups_after_listing: u64,
    releasedir: u64,
    readlink: u64,
    lone_gate_waits: u64,
    max_read_size: u32,
}

fn observe(name: &str, c5: &C5) -> Observed {
    let mut mounted = Mounted::open(name, c5);
    let fs = Arc::new(TestFs::new(Mode::Serve));
    mounted.serve(&fs);
    let (root, files) = (mounted.mnt.clone(), Arc::clone(&fs));
    let observed = start(move || {
        let count = |opcode| files.count(opcode);
        let hello = root.join("hello.txt");

        // A positive name: asked once, then never again, nor its attributes.
        let meta = fs::symlink_metadata(&hello).unwrap();
        assert_eq!((meta.size(), meta.ino(), meta.mode(), meta.uid()), (17, 2, 0o100_644, 0));
        assert_eq!((meta.mtime(), meta.nlink()), (1_000_000_000, 1));
        let lookup_first = count(Opcode::Lookup);
        for _ in 0..5 {
            fs::symlink_metadata(&hello).unwrap();
        }
        let lookup_repeat = count(Opcode::Lookup) - lookup_first;

        // An absent name: asked once, then answered from the negative entry.
        let before = count(Opcode::Lookup);
        let absent = root.join("absent");
        assert_eq!(fs::symlink_metadata(&absent).unwrap_err().kind(), ErrorKind::NotFound);
        let negative_first = count(Opcode::Lookup) - before;
        for _ in 0..5 {
            assert_eq!(fs::symlink_metadata(&absent).unwrap_err().kind(), ErrorKind::NotFound);
        }
        let negative_repeat = count(Opcode::Lookup) - before - negative_first;

        // Open and read: one OPEN for the session, one READ per file.
        assert_eq!(fs::read(&hello).unwrap(), HELLO);
        let (open_first, read_first) = (count(Opcode::Open), count(Opcode::Read));
        for _ in 0..3 {
            assert_eq!(fs::read(&hello).unwrap(), HELLO);
        }
        let read_repeat = count(Opcode::Read) - read_first;
        assert_eq!(fs::read(root.join("big.bin")).unwrap(), support::big());
        let open_later = count(Opcode::Open) - open_first;

        // Listings: one OPENDIR for the session, a listing asked once.
        let list = |dir: &Path| {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let top = list(&root);
        assert_eq!(
            top,
            [
                "big.bin",
                "dir",
                "eio.txt",
                "expire.txt",
                "hello.txt",
                "link",
                "parked-name",
                "parked.txt"
            ]
        );
        let opendir_first = count(Opcode::Opendir);
        let listed = count(Opcode::Readdirplus) + count(Opcode::Readdir);
        assert_eq!(list(&root), top);
        let listing_repeat = count(Opcode::Readdirplus) + count(Opcode::Readdir) - listed;

        // What a listing primes: the names it returned need no LOOKUP.
        let before = count(Opcode::Lookup);
        assert_eq!(list(&root.join("dir")), ["a.txt", "b.txt"]);
        assert_eq!(fs::symlink_metadata(root.join("dir/a.txt")).unwrap().size(), 2);
        assert_eq!(fs::read(root.join("dir/b.txt")).unwrap(), b"b\n");
        let lookups_after_listing = count(Opcode::Lookup) - before;
        let opendir_later = count(Opcode::Opendir) - opendir_first;

        // A symlink target: asked once.
        for _ in 0..3 {
            assert_eq!(fs::read_link(root.join("link")).unwrap(), Path::new("hello.txt"));
        }
        assert_eq!(fs::read(root.join("link")).unwrap(), HELLO);

        // Two lookups in one directory at once: both must be in flight
        // together, or the first waits out its gate alone.
        let gates: Vec<_> = ["gate-1", "gate-2"]
            .map(|gate| {
                let path = root.join(gate);
                thread::spawn(move || fs::symlink_metadata(path).unwrap_err().kind())
            })
            .into_iter()
            .map(|gate| gate.join().unwrap())
            .collect();
        assert_eq!(gates, [ErrorKind::NotFound, ErrorKind::NotFound]);

        Observed {
            lookup_first,
            lookup_repeat,
            negative_first,
            negative_repeat,
            getattr: count(Opcode::Getattr),
            statx: count(Opcode::Other(52)),
            flush: count(Opcode::Other(abi::FLUSH)),
            open_first,
            open_later,
            read_first,
            read_repeat,
            release: count(Opcode::Release),
            opendir_first,
            opendir_later,
            readdirplus: count(Opcode::Readdirplus),
            readdir: count(Opcode::Readdir),
            listing_repeat,
            lookups_after_listing,
            releasedir: count(Opcode::Releasedir),
            readlink: count(Opcode::Readlink),
            lone_gate_waits: files.gate_timeouts.load(Ordering::Relaxed),
            max_read_size: files.max_read.load(Ordering::Relaxed),
        }
    });
    let observed = finish(name, &observed);
    println!("KERNEL-FACT {name}: {observed:?}, {} round trips in all", fs.round_trips());
    observed
}

#[test]
fn c5_costs_what_the_design_counts_on_and_a_session_without_its_flags_costs_more() {
    if skip() {
        return;
    }
    let c5 = observe("c5", &C5::new(4, 256, 192));
    // Infinite timeouts: one LOOKUP per name, present or absent, and no
    // GETATTR but the first of the mount root.
    assert_eq!((c5.lookup_first, c5.lookup_repeat), (1, 0));
    assert_eq!((c5.negative_first, c5.negative_repeat), (1, 0));
    assert_eq!(c5.getattr, 1);
    // FUSE_STATX (protocol 7.39) is asked once by a caller that wants a
    // birth time, as this test's `stat` does, answered ENOSYS and never
    // asked again.
    assert!(c5.statx <= 1, "{c5:?}");
    // FUSE_FLUSH is asked at the first close of a file, answered ENOSYS
    // and never asked again, however many files are closed. More than
    // one only when closes ran at the same moment as the first, which a
    // child process of another test can cause at its exec.
    assert!((1..=3).contains(&c5.flush), "{c5:?}");
    // Zero-message open and opendir: one of each for the session, no
    // release, and what was read stays in the page cache.
    assert_eq!((c5.open_first, c5.open_later, c5.release), (1, 0, 0));
    assert_eq!((c5.read_first, c5.read_repeat), (1, 0));
    assert_eq!((c5.opendir_first, c5.opendir_later, c5.releasedir), (1, 0, 0));
    // READDIRPLUS with cached readdir: no READDIR, a second listing is
    // free, and the listed names need no LOOKUP.
    assert!(c5.readdirplus > 0);
    assert_eq!((c5.readdir, c5.listing_repeat, c5.lookups_after_listing), (0, 0, 0));
    // Cached symlinks, parallel directory operations.
    assert_eq!((c5.readlink, c5.lone_gate_waits), (1, 0));
    assert!(c5.max_read_size as usize <= abi::MAX_REPLY_PAYLOAD);

    // The control: the same calls on a session that sets no INIT flag.
    // It shows that the counts above are the flags' doing, and that the
    // test can tell.
    let mut plain = C5::new(4, 256, 192);
    plain.want_flags = 0;
    let plain = observe("plain", &plain);
    assert_eq!(plain.readdirplus, 0);
    assert!(plain.readdir > 0);
    // `dir` itself and the two names in it.
    assert_eq!(plain.lookups_after_listing, 3);
    assert_eq!(plain.readlink, 4);
    assert_eq!(plain.lone_gate_waits, 1);
    // What does not depend on a flag in the reply: the kernel stops
    // sending OPEN and OPENDIR after the first ENOSYS either way.
    assert_eq!((plain.open_first, plain.open_later, plain.release), (1, 0, 0));
    assert_eq!((plain.opendir_first, plain.opendir_later, plain.releasedir), (1, 0, 0));
    assert_eq!(plain.listing_repeat, 0);
}

#[test]
fn a_reply_is_accepted_only_on_the_descriptor_its_request_was_read_from() {
    if skip() {
        return;
    }
    let mounted = Mounted::open("reply", &C5::new(3, 256, 192));
    let own = &mounted.session.own;
    let mut buffer = vec![0u8; abi::MIN_READ_BUFFER];
    assert!(own.try_recv(&mut buffer).unwrap().is_none(), "the queue is empty");

    let blocked = stat_error(mounted.mnt.join("x"));
    // One queue: a pending request makes every descriptor readable.
    let all: Vec<_> =
        mounted.session.descriptors.iter().map(DevFuse::fd).chain([own.fd()]).collect();
    let deadline = Instant::now() + DEADLINE;
    while linux::poll_readable(&all, Some(QUIET)).unwrap() != [true; 4] {
        assert!(Instant::now() < deadline, "not every descriptor became readable");
    }
    let request = take_lookup(mounted.descriptor(1), "x");
    let reply = negative_entry(unique(&request));

    // The other clones, and the holder's own, refuse the reply; the
    // request stays in flight and the caller blocked.
    for wrong in [mounted.descriptor(0), mounted.descriptor(2), own] {
        assert!(matches!(wrong.send(&[&reply]), Err(TransportError::NotInFlight)));
    }
    assert!(blocked.recv_timeout(QUIET).is_err(), "the caller must still wait");
    assert_eq!(linux::poll_readable(&all, Some(QUIET)).unwrap(), [false; 4]);

    mounted.descriptor(1).send(&[&reply]).unwrap();
    assert_eq!(finish("stat x", &blocked).kind(), ErrorKind::NotFound);
    // Answered once: a second reply finds nothing.
    assert!(matches!(mounted.descriptor(1).send(&[&reply]), Err(TransportError::NotInFlight)));
    println!(
        "KERNEL-FACT {}: a reply on another clone fails with ENOENT and the request stays in \
         flight; one pending request makes every clone readable",
        kernel_release()
    );
}

#[test]
fn a_resend_returns_the_requests_of_every_clone_to_the_one_queue() {
    if skip() {
        return;
    }
    let mounted = Mounted::open("resend", &C5::new(3, 256, 192));
    let resend = abi::resend_notification();

    // Two requests in flight on two clones, a third not yet read.
    let a = stat_error(mounted.mnt.join("ra"));
    let first = unique(&take_lookup(mounted.descriptor(0), "ra"));
    let b = stat_error(mounted.mnt.join("rb"));
    let second = unique(&take_lookup(mounted.descriptor(1), "rb"));
    let c = stat_error(mounted.mnt.join("rc"));
    while !linux::poll_readable(&[mounted.descriptor(2).fd()], Some(DEADLINE)).unwrap()[0] {}
    assert_eq!(first & abi::UNIQUE_RESEND, 0);

    // The notification is taken whole, on a clone that read nothing.
    mounted.descriptor(2).send(&[&resend]).unwrap();
    // The old replies no longer find their requests.
    let stale = OutHeader::error(first, Errno::EIO).encode();
    assert!(matches!(mounted.descriptor(0).send(&[&stale]), Err(TransportError::NotInFlight)));

    // All three now come from one clone: the two that were in flight
    // first, marked, then the one that was only pending. (The two were
    // on different clones; the kernel walks its clones in the order they
    // were made.)
    let mut order = Vec::new();
    for _ in 0..3 {
        let request = next(mounted.descriptor(2), DEADLINE).expect("three requests are queued");
        order.push((String::from_utf8_lossy(lookup_name(&request)).into_owned(), unique(&request)));
    }
    println!("KERNEL-FACT {}: after a resend the queue holds {order:x?}", kernel_release());
    let third = order[2].1;
    assert_eq!(
        order,
        [
            ("ra".to_owned(), first | abi::UNIQUE_RESEND),
            ("rb".to_owned(), second | abi::UNIQUE_RESEND),
            ("rc".to_owned(), third),
        ]
    );
    assert_eq!(third & abi::UNIQUE_RESEND, 0);
    assert!(next(mounted.descriptor(0), QUIET).is_none());

    // A second resend: the same requests again, each with the same key;
    // one that was resent before keeps its id as it is. Their order is
    // that of the kernel's per-descriptor hash lists, not of their age.
    mounted.descriptor(0).send(&[&resend]).unwrap();
    let mut again = Vec::new();
    for _ in 0..3 {
        again.push(unique(&next(mounted.descriptor(1), DEADLINE).expect("three requests again")));
    }
    println!("KERNEL-FACT {}: after a second resend the queue holds {again:x?}", kernel_release());
    let mut keys: Vec<u64> = again.iter().map(|id| abi::request_key(*id)).collect();
    keys.sort_unstable();
    assert_eq!(keys, [first, second, third]);
    assert!(again.iter().all(|id| id & abi::UNIQUE_RESEND != 0));

    // A reply repeats the id as it was last read, on the clone that read it.
    let with_old_id = negative_entry(first);
    assert!(matches!(
        mounted.descriptor(1).send(&[&with_old_id]),
        Err(TransportError::NotInFlight)
    ));
    for id in again {
        mounted.descriptor(1).send(&[&negative_entry(id)]).unwrap();
    }
    for (what, result) in [("ra", &a), ("rb", &b), ("rc", &c)] {
        assert_eq!(finish(what, result).kind(), ErrorKind::NotFound);
    }

    // With nothing in flight a resend is taken and does nothing.
    mounted.descriptor(1).send(&[&resend]).unwrap();
    assert!(next(mounted.descriptor(1), QUIET).is_none());
}

#[test]
fn an_interrupt_names_its_request_as_it_was_last_sent() {
    if skip() {
        return;
    }
    let mounted = Mounted::open("interrupt", &C5::new(3, 256, 192));
    let mut caller = Command::new("stat")
        .arg(mounted.mnt.join("sig"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let first = unique(&take_lookup(mounted.descriptor(0), "sig"));
    mounted.descriptor(1).send(&[&abi::resend_notification()]).unwrap();
    let resent = unique(&next(mounted.descriptor(1), DEADLINE).expect("the LOOKUP again"));
    assert_eq!(resent, first | abi::UNIQUE_RESEND);

    let killed = Command::new("kill").args(["-TERM", &caller.id().to_string()]).status().unwrap();
    assert!(killed.success());
    let interrupt = next(mounted.descriptor(2), DEADLINE).expect("an INTERRUPT");
    let header = InHeader::parse(&interrupt).unwrap();
    assert_eq!(header.opcode, Opcode::Interrupt);
    assert_eq!(abi::interrupt_target(&interrupt), Some(resent));
    println!(
        "KERNEL-FACT {}: INTERRUPT {:#x} names {resent:#x}, the id with the resend bit",
        kernel_release(),
        header.unique
    );
    // A caller whose request was read cannot die before the answer.
    thread::sleep(QUIET);
    assert!(caller.try_wait().unwrap().is_none(), "the caller waits for its request");

    mounted.descriptor(1).send(&[&OutHeader::error(resent, Errno::EINTR).encode()]).unwrap();
    let status = finish("the killed caller", &start(move || caller.wait().unwrap()));
    assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(15));
}

#[test]
fn a_clone_keeps_its_requests_while_any_copy_is_open_and_fails_them_when_the_last_closes() {
    if skip() {
        return;
    }
    let mounted = Mounted::open("copies", &C5::new(2, 256, 192));
    let clone = DevFuse::new(linux::clone_session(mounted.descriptor(0).fd()).unwrap());

    // Read on one copy, close it, answer on a duplicate: what a snapfs
    // that dies does to the holder's descriptors.
    let kept = stat_error(mounted.mnt.join("ea"));
    let request = take_lookup(&clone, "ea");
    let duplicate = DevFuse::new(clone.fd().try_clone().unwrap());
    drop(clone);
    assert!(kept.recv_timeout(QUIET).is_err(), "the request must stay in flight");
    duplicate.send(&[&negative_entry(unique(&request))]).unwrap();
    assert_eq!(finish("stat ea", &kept).kind(), ErrorKind::NotFound);

    // Close the last copy with a request in flight: the caller fails at
    // once. This is why the holder, not snapfs, makes every clone.
    let lost = stat_error(mounted.mnt.join("eb"));
    take_lookup(&duplicate, "eb");
    drop(duplicate);
    let error = finish("stat eb", &lost);
    println!(
        "KERNEL-FACT {}: closing the last copy of a clone fails its requests: {error}",
        kernel_release()
    );
    assert_eq!(error.raw_os_error(), Some(103), "ECONNABORTED");

    // The session itself goes on.
    let after = stat_error(mounted.mnt.join("ec"));
    let request = take_lookup(mounted.descriptor(1), "ec");
    mounted.descriptor(1).send(&[&negative_entry(unique(&request))]).unwrap();
    assert_eq!(finish("stat ec", &after).kind(), ErrorKind::NotFound);
}

#[test]
fn a_read_that_fails_is_asked_a_second_time_before_the_caller_sees_the_error() {
    if skip() {
        return;
    }
    let mut mounted = Mounted::open("eio", &C5::new(2, 256, 192));
    let fs = Arc::new(TestFs::new(Mode::Serve));
    mounted.serve(&fs);
    let failed = start({
        let path = mounted.mnt.join("eio.txt");
        move || fs::read(path).unwrap_err()
    });
    let error = finish("read eio.txt", &failed);
    assert_eq!(error.raw_os_error(), Some(Errno::EIO.0));
    let reads = fs.count(Opcode::Read);
    println!(
        "KERNEL-FACT {}: one read(2) whose READ is answered EIO costs {reads} READ requests: \
         the read-ahead, then the page again",
        kernel_release()
    );
    // What a parked READ costs its first reader at the bound: two park
    // timeouts.
    assert_eq!(reads, 2);
    // The error is not cached, so the next read asks again; the page it
    // failed to fill is still there, so there is no read-ahead: once.
    let again = start({
        let path = mounted.mnt.join("eio.txt");
        move || fs::read(path).unwrap_err()
    });
    assert_eq!(finish("read eio.txt again", &again).raw_os_error(), Some(Errno::EIO.0));
    assert_eq!(fs.count(Opcode::Read), reads + 1);
}

#[test]
fn round_trips_cost_this_much_here() {
    if skip() {
        return;
    }
    const FILES: u64 = 2000;
    let mut mounted = Mounted::open("cost", &C5::new(4, 256, 192));
    let fs = Arc::new(TestFs::new(Mode::Serve));
    mounted.serve(&fs);
    let root = mounted.mnt.clone();
    let timed = start(move || {
        // Warm what is paid once per session: the root, OPEN, STATX.
        fs::read(root.join("hello.txt")).unwrap();
        let mut lookups = Vec::new();
        let mut reads = Vec::new();
        for n in 0..FILES {
            let path = root.join(format!("f{n}"));
            let begun = Instant::now();
            let meta = fs::symlink_metadata(&path).unwrap();
            lookups.push(begun.elapsed());
            assert_eq!(meta.size(), 4096);
            let file = fs::File::open(&path).unwrap();
            let mut content = vec![0u8; 4096];
            let begun = Instant::now();
            std::os::unix::fs::FileExt::read_exact_at(&file, &mut content, 0).unwrap();
            reads.push(begun.elapsed());
            assert_eq!(content, support::small(n));
        }
        // The same calls again reach no daemon.
        let begun = Instant::now();
        for n in 0..FILES {
            assert_eq!(fs::read(root.join(format!("f{n}"))).unwrap().len(), 4096);
        }
        (lookups, reads, begun.elapsed())
    });
    let (mut lookups, mut reads, warm) = finish("the timed calls", &timed);
    // One LOOKUP and one READ per file, whatever the load, and hello.txt;
    // the second pass added none.
    assert_eq!((fs.count(Opcode::Lookup), fs.count(Opcode::Read)), (FILES + 1, FILES + 1));
    assert_eq!(fs.count(Opcode::Open), 1);
    let load = std::fs::read_to_string("/proc/loadavg").unwrap();
    for (what, times) in [("LOOKUP", &mut lookups), ("READ 4 KiB", &mut reads)] {
        times.sort();
        println!(
            "ROUND-TRIP {what}: n {FILES}, min {:?}, median {:?}, p99 {:?}; 4 request threads, \
             placement free, loadavg {}",
            times[0],
            times[times.len() / 2],
            times[times.len() * 99 / 100],
            load.trim()
        );
    }
    println!("ROUND-TRIP warm: {FILES} open+read+close again in {warm:?}, 0 requests");
}
