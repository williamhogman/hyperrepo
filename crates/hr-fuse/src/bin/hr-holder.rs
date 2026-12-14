//! `hr-holder`: keeps the FUSE session of a node.
//!
//! Usage: see [`hr_fuse::holder::HolderArgs::USAGE`]. A service unit runs
//! `hr-holder $(hr holder-args)`, so that every number comes from the
//! node's configuration.
//!
//! Start order on a node: `hr-holder`, then `snapfs`, then `hyperrepod`.
//! The holder mounts snapfs at `<run>/snap`, completes INIT, clones the
//! descriptors, creates the node table memfd and listens on
//! `<run>/holder.sock`. It links `hr-common` and nothing else of the
//! workspace, reads no configuration file and does as little as it can:
//! it is the one process whose death loses the session.
//!
//! One thread: a `poll(2)` loop over the termination signals, the
//! socket, the attached connection and, only while detached, the
//! holder's own FUSE descriptor, with a timer for parked requests. The
//! states and the protocol are those of [`hr_fuse::holder`].
//!
//! One holder runs per run directory: it holds a lock on the directory
//! for as long as it lives. A holder that finds the mount of a dead
//! holder at `<run>/snap` detaches it and mounts a new session.
//!
//! Stop: SIGTERM or SIGINT. The holder unmounts `<run>/snap`, removes
//! its socket and exits 0. With overlays still mounted over the session
//! the mount is busy; it is then detached lazily and the session is lost
//! for them, which the holder says on stderr.
//!
//! Exit codes are those of `hr_common::ErrorKind`: 2 for a wrong command
//! line, 6 when a system call failed or the session ended under the
//! holder, 7 when the kernel cannot run configuration c5.

use std::io::Write;
use std::process::ExitCode;

use hr_fuse::holder::HolderArgs;

fn main() -> ExitCode {
    let args = match HolderArgs::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "hr-holder: {message}\n{}", HolderArgs::USAGE);
            return ExitCode::from(hr_common::ErrorKind::Invalid.exit_code());
        }
    };
    match run::run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            use hr_common::error::Classify;
            let _ = writeln!(std::io::stderr(), "hr-holder: {error}");
            ExitCode::from(error.kind().exit_code())
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod run {
    use hr_fuse::FuseError;
    use hr_fuse::holder::HolderArgs;

    pub(crate) fn run(_args: &HolderArgs) -> Result<(), FuseError> {
        Err(FuseError::Unsupported("hr-holder keeps a Linux FUSE session".to_owned()))
    }
}

#[cfg(target_os = "linux")]
mod run {
    use std::fs;
    use std::io::{self, Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::path::Path;
    use std::time::Instant;

    use hr_common::RunLayout;
    use hr_fuse::holder::{
        self, Handover, HolderAction, HolderArgs, HolderCore, PacketKind, decode_ages,
        encode_counters,
    };
    use hr_fuse::linux::{self, DevFuse, Session};
    use hr_fuse::session::{C5, check_kernel_request_timeout};
    use hr_fuse::{FuseError, Transport, TransportError, abi};

    /// The index `HolderCore` gets for the holder's own descriptor, the
    /// only one it reads.
    const OWN: u16 = 0;

    fn say(message: &str) {
        let _ = writeln!(io::stderr(), "hr-holder: {message}");
    }

    fn failed(op: &'static str) -> impl FnOnce(io::Error) -> FuseError {
        move |source| FuseError::Os { op, source }
    }

    /// Who is on the other end of the socket.
    enum State {
        /// Nobody: the holder reads the FUSE queue.
        Detached,
        /// A snapfs that was sent the handover and has not said `Serving`.
        /// The FORGET messages it was sent are kept until it does.
        HandingOver { connection: OwnedFd, forgets: Vec<Vec<u8>> },
        /// A serving snapfs: the holder reads nothing from the kernel.
        Attached { connection: OwnedFd },
    }

    pub(crate) fn run(args: &HolderArgs) -> Result<(), FuseError> {
        let layout = RunLayout::new(&args.run_dir);
        let mountpoint = layout.snap_mount();
        let socket = layout.holder_socket();

        check_kernel_request_timeout(
            sysctl("/proc/sys/fs/fuse/default_request_timeout")?,
            sysctl("/proc/sys/fs/fuse/max_request_timeout")?,
        )?;
        // Searchable by every user and listable by none: the hook and
        // `hr` run as the worktree's owner and must reach
        // `<run>/agent.sock` by name. What must stay root's has its own
        // fence: the session mount has no `allow_other`, the holder and
        // snapfs sockets are mode 0600, and the agent keeps `hold/` and
        // `private/` at mode 0700.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o711)
            .create(&args.run_dir)
            .map_err(failed("create the run directory"))?;
        // One holder per run directory, for as long as this process
        // lives: the lock goes with the process, however it ends. Taken
        // before anything under the directory is touched.
        let lock = fs::File::open(&args.run_dir).map_err(failed("open the run directory"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(FuseError::Os {
                    op: "start",
                    source: io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!("another hr-holder holds {}", args.run_dir.display()),
                    ),
                });
            }
            Err(fs::TryLockError::Error(error)) => {
                return Err(failed("lock the run directory")(error));
            }
        }
        match fs::remove_file(&socket) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(failed("remove the socket of a dead holder")(error)),
        }
        detach_dead_sessions(&mountpoint)?;
        match fs::DirBuilder::new().mode(0o755).create(&mountpoint) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(failed("create the mount point")(error)),
        }

        let signals = linux::termination_signals()?;
        let c5 = C5::new(u32::from(args.threads), args.max_background, args.congestion_threshold);
        let session = linux::open_session(&mountpoint, &c5)?;
        say(&format!(
            "mounted {} with {} descriptors; kernel FUSE protocol 7.{}, offered {:#x}, in effect \
             {:#x}",
            mountpoint.display(),
            session.descriptors.len(),
            session.negotiated.minor,
            session.offered.flags,
            session.negotiated.flags
        ));

        let served = serve(args, &session, &socket, &signals);
        // The lock is held until the mount and the socket are gone.
        let _lock = lock;
        let removed = match fs::remove_file(&socket) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(failed("remove the socket")(error))
            }
            _ => Ok(()),
        };
        let unmounted = end_session(&mountpoint);
        served.and(removed).and(unmounted)
    }

    /// A sysctl that holds one number; `None` when the kernel does not
    /// have it. A value that does not parse fails closed.
    fn sysctl(path: &'static str) -> Result<Option<u32>, FuseError> {
        match fs::read_to_string(path) {
            Ok(text) => text.trim().parse().map(Some).map_err(|_| {
                FuseError::Unsupported(format!("{path} holds {:?}, not a number", text.trim()))
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(FuseError::Os { op: "read a fuse sysctl", source }),
        }
    }

    /// A holder that was killed leaves its mount behind, dead. Nothing can
    /// serve it again, so it is detached before the new session is
    /// mounted in its place; overlays over it stay bound to it and are
    /// refused by attach.
    fn detach_dead_sessions(mountpoint: &Path) -> Result<(), FuseError> {
        // More than a few stacked mounts is not a dead holder's doing.
        for _ in 0..16 {
            if !is_mount_point(mountpoint) || !linux::unmount(mountpoint, true)? {
                return Ok(());
            }
            say(&format!("detached the mount of a dead session at {}", mountpoint.display()));
        }
        Err(FuseError::Os {
            op: "start",
            source: io::Error::other(format!(
                "{} is still a mount point after 16 unmounts",
                mountpoint.display()
            )),
        })
    }

    /// Whether something is mounted at `path`: it is on another device
    /// than its parent, or, as the root of a dead FUSE session, cannot be
    /// examined at all.
    fn is_mount_point(path: &Path) -> bool {
        match (fs::metadata(path), path.parent().map(fs::metadata)) {
            (Ok(at), Some(Ok(parent))) => at.dev() != parent.dev(),
            (Ok(_), _) => false,
            (Err(error), _) => error.kind() != io::ErrorKind::NotFound,
        }
    }

    /// Unmount at stop. A busy mount has overlays over it: the session is
    /// lost for them either way once this process exits, so it is
    /// detached and the loss is said.
    fn end_session(mountpoint: &Path) -> Result<(), FuseError> {
        match linux::unmount(mountpoint, false) {
            // Unmounted here, or by someone else before.
            Ok(_) => Ok(()),
            Err(busy) => {
                say(&format!(
                    "{} is in use ({busy}); detaching it: mounts over this session are dead",
                    mountpoint.display()
                ));
                linux::unmount(mountpoint, true).map(|_| ())
            }
        }
    }

    fn session_id() -> Result<u64, FuseError> {
        let mut bytes = [0u8; 8];
        fs::File::open("/dev/urandom")
            .and_then(|mut random| random.read_exact(&mut bytes))
            .map_err(failed("draw the session generation"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn serve(
        args: &HolderArgs,
        session: &Session,
        socket: &Path,
        signals: &OwnedFd,
    ) -> Result<(), FuseError> {
        let node_table = linux::node_memfd(args.node_table_reserve)?;
        let hello = Handover {
            session: session_id()?,
            negotiated: session.negotiated,
            threads: args.threads,
            node_table_reserve: args.node_table_reserve,
            park_timeout_ms: u32::try_from(args.park_timeout.as_millis()).unwrap_or(u32::MAX),
        };
        let listener = linux::listen(socket)?;
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600))
            .map_err(failed("restrict the socket"))?;
        say(&format!("session {:016x} listens on {}", hello.session, socket.display()));

        let own = &session.own;
        let mut core = HolderCore::new(args.park_timeout);
        let mut state = State::Detached;
        let mut request = vec![0u8; abi::MIN_READ_BUFFER];
        let mut packet = Vec::new();
        loop {
            let now = Instant::now();
            let mut timeout = None;
            if matches!(state, State::Detached) {
                for expired in core.expire(now) {
                    reply(own, &expired.reply)?;
                }
                timeout = core.next_expiry().map(|at| at.saturating_duration_since(now));
            }
            let mut fds = vec![signals, &listener];
            match &state {
                State::Detached => fds.push(own.fd()),
                State::HandingOver { connection, .. } | State::Attached { connection } => {
                    fds.push(connection);
                }
            }
            let ready = linux::poll_readable(&fds, timeout)?;
            if ready[0] {
                say("stopping on a signal");
                return Ok(());
            }
            if ready[1] {
                match linux::accept(&listener, args.park_timeout) {
                    Ok(connection) if matches!(state, State::Detached) => {
                        state = hand_over(&mut core, session, &node_table, &hello, connection)?;
                        continue;
                    }
                    // One snapfs at a time: closing is the refusal.
                    Ok(_refused) => say("refused a second snapfs while one is attached"),
                    // A connection that cannot be accepted is the peer's
                    // loss, never the session's.
                    Err(error) => say(&format!("a connection was not accepted: {error}")),
                }
            }
            if !ready[2] {
                continue;
            }
            state = match state {
                State::Detached => {
                    while let Some(len) = own.try_recv(&mut request)? {
                        match core.on_request(OWN, &request[..len], Instant::now()) {
                            HolderAction::Reply(answer) => reply(own, &answer)?,
                            HolderAction::ReplyOn { reply: answer, .. } => reply(own, &answer)?,
                            HolderAction::Parked | HolderAction::Kept | HolderAction::Nothing => {}
                        }
                    }
                    State::Detached
                }
                State::HandingOver { connection, forgets } => {
                    match on_packet(&mut core, &connection, &mut packet) {
                        Some(Some(PacketKind::Serving)) => {
                            say("a snapfs serves");
                            State::Attached { connection }
                        }
                        Some(_) => State::HandingOver { connection, forgets },
                        None => {
                            core.restore_forgets(forgets);
                            detach(&mut core, own)?
                        }
                    }
                }
                State::Attached { connection } => {
                    match on_packet(&mut core, &connection, &mut packet) {
                        Some(_) => State::Attached { connection },
                        None => detach(&mut core, own)?,
                    }
                }
            };
        }
    }

    /// Write a reply of the holder on its own descriptor. A request that
    /// is no longer in flight was ended by the kernel (its caller was
    /// killed, or it was interrupted): nothing is owed. A session that is
    /// gone ends the holder. Any other refusal is a defect of the reply;
    /// it is said and the holder goes on, because stopping would lose the
    /// session for every worktree.
    fn reply(own: &DevFuse, reply: &[u8]) -> Result<(), FuseError> {
        match own.send(&[reply]) {
            Ok(()) | Err(TransportError::NotInFlight) => Ok(()),
            Err(TransportError::SessionGone) => Err(TransportError::SessionGone.into()),
            Err(TransportError::Io(error)) => {
                say(&format!("the kernel refused a reply: {error}"));
                Ok(())
            }
        }
    }

    /// A snapfs connected while detached: stop reading, send it the
    /// session and what was kept. No request crosses: the snapfs writes
    /// the resend notification and reads them itself.
    fn hand_over(
        core: &mut HolderCore,
        session: &Session,
        node_table: &OwnedFd,
        hello: &Handover,
        connection: OwnedFd,
    ) -> Result<State, FuseError> {
        let parked = core.parked();
        let batch = core.begin_handover(Instant::now());
        let mut fds = vec![node_table];
        fds.extend(session.descriptors.iter().map(DevFuse::fd));
        let mut passed: &[&OwnedFd] = &fds;
        for packet in batch.packets(hello) {
            if let Err(error) = linux::send_packet(&connection, &packet, passed) {
                say(&format!("a handover failed: {error}"));
                core.restore_forgets(batch.forgets);
                return detach(core, &session.own);
            }
            passed = &[];
        }
        say(&format!(
            "handed over to a snapfs: {} forgets, {parked} parked requests, {} request ages",
            batch.forgets.len(),
            batch.ages.len()
        ));
        Ok(State::HandingOver { connection, forgets: batch.forgets })
    }

    /// The connection is gone, with or without `Release`: every request
    /// the snapfs read and did not answer is asked back, and the holder
    /// reads.
    fn detach(core: &mut HolderCore, own: &DevFuse) -> Result<State, FuseError> {
        core.on_detach(Instant::now());
        own.send(&[&abi::resend_notification()])?;
        say("no snapfs: wrote the resend notification and reads the queue");
        Ok(State::Detached)
    }

    /// Take one packet of the snapfs. `None`: the connection is closed.
    /// Otherwise the kind, `None` inside for one this build does not
    /// know. A packet that does not parse is said and skipped: dropping a
    /// serving snapfs for it would fail requests that it can answer.
    fn on_packet(
        core: &mut HolderCore,
        connection: &OwnedFd,
        packet: &mut Vec<u8>,
    ) -> Option<Option<PacketKind>> {
        match linux::recv_packet(connection, packet) {
            Ok(_descriptors) if packet.is_empty() => return None,
            Ok(_descriptors) => {}
            Err(error @ FuseError::Malformed { .. }) => {
                say(&format!("skipped a packet: {error}"));
                return Some(None);
            }
            Err(error) => {
                say(&format!("the snapfs connection failed: {error}"));
                return None;
            }
        }
        let (kind, body) = match holder::split_packet(packet) {
            Ok(split) => split,
            Err(error) => {
                say(&format!("skipped a packet: {error}"));
                return Some(None);
            }
        };
        match kind {
            Some(PacketKind::Ages) => match decode_ages(body) {
                Ok(ages) => core.on_ages(&ages, Instant::now()),
                Err(error) => say(&format!("skipped a packet: {error}")),
            },
            Some(PacketKind::Counters) => {
                let answer =
                    holder::packet(PacketKind::Counters, &encode_counters(core.counters()));
                if let Err(error) = linux::send_packet(connection, &answer, &[]) {
                    say(&format!("the counters were not sent: {error}"));
                }
            }
            Some(PacketKind::Release) => say("the snapfs announced a planned restart"),
            Some(
                PacketKind::Serving
                | PacketKind::Hello
                | PacketKind::Forget
                | PacketKind::HandoverEnd,
            )
            | None => {}
        }
        Some(kind)
    }
}
