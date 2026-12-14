//! Support for the tests that run on the Linux VM: a system clock, a
//! tiny responder that answers `hr-fsmonitor` from the library, and
//! mount helpers.
//!
//! The responder is the agent's hook path in miniature
//! (`docs/design/02-crates-and-interfaces.md`, section 10.4, "git status
//! through the hook"): the epoch binding, the cookie, `rules::answer`
//! over the real upper, verdicts from one stock `git check-ignore` with
//! no lock held, the durable seen set. It is test code: the agent's own
//! implementation is `hyperrepod`.

// Not every test binary uses every helper.
#![allow(dead_code)]
// `clock_gettime(2)`: std has no boot clock.
#![allow(unsafe_code)]

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use hr_common::clock::{BootId, Clock};
use hr_common::durable::checksum64;
use hr_common::error::{Classify, ErrorInfo};
use hr_common::frame::{FrameKind, FsmonitorQuery, encode_error, read_frame, write_frame};
use hr_common::{Epoch, Stamp, WorktreeId};
use hr_track::answer::Paths;
use hr_track::judge::{EpochBinding, NotHonoured, TrackState};
use hr_track::rules::{self, Inputs, Outcome, RuleOptions};
use hr_track::seen::SeenFile;
use hr_track::unvouched::{UnvouchedCache, UnvouchedNames};
use hr_track::upper::linux::{KernelXattrs, XattrNamespace};
use hr_track::upper::{BaseDirs, DirUpper};
use hr_track::{SeenSet, TrackError};

/// The clocks of the machine.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SystemClock {
    boot_id: BootId,
}

impl SystemClock {
    pub(crate) fn new() -> SystemClock {
        let text = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        let hex: String = text.chars().filter(char::is_ascii_hexdigit).collect();
        let id = u128::from_str_radix(&hex, 16).unwrap().to_be_bytes();
        SystemClock { boot_id: BootId(id) }
    }

    fn read(clock: libc::clockid_t) -> u64 {
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `time` is a valid timespec for the kernel to fill, and
        // both clock ids exist on every Linux this suite runs on.
        let status = unsafe { libc::clock_gettime(clock, &raw mut time) };
        assert_eq!(status, 0, "clock_gettime failed");
        u64::try_from(time.tv_sec).unwrap() * 1_000_000_000 + u64::try_from(time.tv_nsec).unwrap()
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

/// The change time of a file, in nanoseconds.
pub(crate) fn ctime_ns(path: &Path) -> u64 {
    let meta = fs::symlink_metadata(path).unwrap();
    u64::try_from(meta.ctime()).unwrap() * 1_000_000_000 + u64::try_from(meta.ctime_nsec()).unwrap()
}

/// Touch a cookie file and return its new change time.
pub(crate) fn touch_cookie(path: &Path) -> io::Result<u64> {
    let file = fs::OpenOptions::new().write(true).create(true).truncate(false).open(path)?;
    file.set_modified(SystemTime::now())?;
    let meta = file.metadata()?;
    Ok(u64::try_from(meta.ctime()).unwrap_or(0) * 1_000_000_000
        + u64::try_from(meta.ctime_nsec()).unwrap_or(0))
}

/// The directories of a plain directory tree: the snapshot below an
/// overlay, read from the lower itself.
#[derive(Debug, Clone)]
pub(crate) struct DirBase(pub PathBuf);

impl BaseDirs for DirBase {
    fn subdirectories(
        &self,
        base_dir: &[u8],
        visit: &mut dyn FnMut(&[u8]),
    ) -> Result<(), TrackError> {
        fn below(dir: &Path, relative: &mut Vec<u8>, visit: &mut dyn FnMut(&[u8])) {
            let Ok(entries) = fs::read_dir(dir) else { return };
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
        let start = self.0.join(std::ffi::OsStr::from_bytes(base_dir));
        below(&start, &mut Vec::new(), visit);
        Ok(())
    }
}

/// How a responder is set up.
#[derive(Debug, Clone)]
pub(crate) struct ResponderConfig {
    /// The socket the hook connects to.
    pub(crate) socket: PathBuf,
    /// The worktree it answers for.
    pub(crate) worktree: WorktreeId,
    /// The overlay's upper directory.
    pub(crate) upper: PathBuf,
    /// The overlay's lower directory.
    pub(crate) lower: PathBuf,
    /// Where the seen set and the cookie live: on the upper's file
    /// system.
    pub(crate) state: PathBuf,
    /// The mounted worktree: where `git check-ignore` runs.
    pub(crate) mount: PathBuf,
    /// The worktree's git directory, for `info/exclude`.
    pub(crate) git_dir: PathBuf,
    /// Where the overlay keeps its attributes.
    pub(crate) namespace: XattrNamespace,
    /// Names of unvouched roots.
    pub(crate) unvouched: Vec<String>,
    /// The S2 fallback switch.
    pub(crate) options: RuleOptions,
    /// The git program and the environment of `git check-ignore`.
    pub(crate) git: (OsString, Vec<(String, OsString)>),
}

/// What an answer was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Said {
    /// `/`.
    Everything,
    /// No path.
    Nothing,
    /// This many paths.
    Paths(u64),
    /// The hook was failed on purpose, or the query could not be
    /// answered.
    Failed,
}

/// One answered query.
#[derive(Debug, Clone)]
pub(crate) struct Logged {
    pub(crate) token: Vec<u8>,
    pub(crate) said: Said,
    pub(crate) not_honoured: Option<NotHonoured>,
    pub(crate) walked: u64,
    pub(crate) seen_added: u64,
    pub(crate) verdict_rounds: u32,
    pub(crate) took: Duration,
    /// Why the query failed, when it did.
    pub(crate) error: Option<String>,
    /// The epoch ended at this query, for this reason.
    pub(crate) epoch_ended: Option<String>,
}

struct State {
    seen: SeenFile,
    verdicts: UnvouchedCache,
    creation: Option<(Epoch, Stamp)>,
    epochs: u64,
}

/// A running responder.
pub(crate) struct Responder {
    config: ResponderConfig,
    clock: SystemClock,
    state: Mutex<State>,
    log: Mutex<Vec<Logged>>,
    failing: AtomicBool,
    stopping: AtomicBool,
}

/// A fresh, issuable epoch.
fn fresh_epoch() -> Epoch {
    let mut bytes = [0u8; 8];
    fs::File::open("/dev/urandom")
        .and_then(|mut file| io::Read::read_exact(&mut file, &mut bytes))
        .unwrap();
    let epoch = Epoch(u64::from_le_bytes(bytes));
    if epoch.is_issuable() { epoch } else { Epoch(1) }
}

impl Responder {
    /// Open or create the seen set, bind the socket and serve on a
    /// thread until [`Responder::stop`].
    pub(crate) fn start(config: ResponderConfig) -> Arc<Responder> {
        let clock = SystemClock::new();
        fs::create_dir_all(&config.state).unwrap();
        KernelXattrs::new(config.namespace).check_readable().unwrap();
        let now = EpochBinding::now(&clock, 1).unwrap();
        let (seen, _) =
            SeenFile::open(&config.state.join("seen"), config.worktree, now, fresh_epoch())
                .unwrap();
        let _ = fs::remove_file(&config.socket);
        let listener = UnixListener::bind(&config.socket).unwrap();
        let responder = Arc::new(Responder {
            config,
            clock,
            state: Mutex::new(State {
                seen,
                verdicts: UnvouchedCache::new(),
                creation: None,
                epochs: 0,
            }),
            log: Mutex::new(Vec::new()),
            failing: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
        });
        let serving = Arc::clone(&responder);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if serving.stopping.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = stream {
                    serving.serve(stream);
                }
            }
        });
        responder
    }

    /// Stop serving and remove the socket.
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.config.socket);
        let _ = fs::remove_file(&self.config.socket);
    }

    /// Make every query fail, as an agent that is down does.
    pub(crate) fn fail(&self, on: bool) {
        self.failing.store(on, Ordering::SeqCst);
    }

    /// The worktree is created: what the creation token stands for is
    /// the current epoch and the cookie's change time now.
    pub(crate) fn mark_created(&self) -> Stamp {
        let stamp = Stamp::from_ctime_ns(touch_cookie(&self.cookie()).unwrap());
        let mut state = self.state.lock().unwrap();
        state.creation = Some((state.seen.epoch(), stamp));
        stamp
    }

    /// An agent restart: what lived in memory is gone, the seen set is
    /// opened again.
    pub(crate) fn restart(&self) {
        let mut state = self.state.lock().unwrap();
        let now = EpochBinding::now(&self.clock, 1).unwrap();
        let path = self.config.state.join("seen");
        let (seen, _) = SeenFile::open(&path, self.config.worktree, now, fresh_epoch()).unwrap();
        state.seen = seen;
        state.verdicts = UnvouchedCache::new();
    }

    /// The answers so far.
    pub(crate) fn log(&self) -> Vec<Logged> {
        self.log.lock().unwrap().clone()
    }

    /// Forget the answers so far.
    pub(crate) fn clear_log(&self) {
        self.log.lock().unwrap().clear();
    }

    /// The paths of the seen set.
    pub(crate) fn seen_paths(&self) -> Vec<Vec<u8>> {
        let state = self.state.lock().unwrap();
        let mut out = Vec::new();
        state.seen.for_each(&mut |path| out.push(path.to_vec()));
        out
    }

    fn cookie(&self) -> PathBuf {
        self.config.state.join("cookie")
    }

    fn serve(&self, mut stream: UnixStream) {
        let mut payload = Vec::new();
        let Ok(Some(FrameKind::FsmonitorQuery)) = read_frame(&mut stream, &mut payload) else {
            return;
        };
        let started = Instant::now();
        let mut logged = Logged {
            token: Vec::new(),
            said: Said::Failed,
            not_honoured: None,
            walked: 0,
            seen_added: 0,
            verdict_rounds: 0,
            took: Duration::ZERO,
            error: None,
            epoch_ended: None,
        };
        let reply =
            FsmonitorQuery::decode(&payload).map_err(|error| error.to_string()).and_then(|query| {
                logged.token = query.token.to_vec();
                if query.worktree != self.config.worktree.to_text() {
                    return Err("a query for another worktree".to_owned());
                }
                if self.failing.load(Ordering::SeqCst) {
                    return Err("failing on purpose".to_owned());
                }
                self.answer(query.token, &mut logged)
                    .map_err(|error| format!("{}: {error}", error.code()))
            });
        logged.took = started.elapsed();
        logged.error = reply.as_ref().err().cloned();
        self.log.lock().unwrap().push(logged);
        let _ = match reply {
            Ok(bytes) => write_frame(&mut stream, FrameKind::FsmonitorAnswer, &bytes),
            Err(message) => {
                let info = ErrorInfo {
                    kind: hr_common::ErrorKind::Unavailable,
                    code: "responder.failed".to_owned(),
                    message,
                };
                write_frame(&mut stream, FrameKind::Error, &encode_error(&info))
            }
        };
        let _ = stream.flush();
    }

    /// What decides ignore results outside the worktree, by content.
    fn external_inputs(&self) -> u64 {
        let exclude = fs::read(self.config.git_dir.join("info/exclude")).unwrap_or_default();
        checksum64(&exclude)
    }

    fn answer(&self, token: &[u8], logged: &mut Logged) -> Result<Vec<u8>, TrackError> {
        // No lock is held for the hash, nor for git below.
        let external_inputs = self.external_inputs();
        let upper = DirUpper::new(&self.config.upper, KernelXattrs::new(self.config.namespace));
        let base = DirBase(self.config.lower.clone());
        let names = UnvouchedNames::new(&self.config.unvouched);
        let unreadable = |what: &str| TrackError::Ignore {
            path: self.config.mount.display().to_string(),
            detail: what.to_owned(),
        };
        for _round in 0..3 {
            let requests = {
                let mut state = self.state.lock().unwrap();
                let binding = match state.seen.binding().check(&self.clock, 1) {
                    Ok(binding) => binding,
                    Err(ended) => {
                        // The epoch ended: a new incarnation.
                        logged.epoch_ended = Some(format!("{ended:?}"));
                        let now = EpochBinding::now(&self.clock, 1)
                            .map_err(|_| unreadable("the clock offset is unsteady"))?;
                        let path = self.config.state.join("seen");
                        let (seen, _) =
                            SeenFile::open(&path, self.config.worktree, now, fresh_epoch())?;
                        state.seen = seen;
                        state.epochs += 1;
                        now
                    }
                };
                let cookie = touch_cookie(&self.cookie())
                    .map_err(|source| TrackError::Upper { path: "cookie".to_owned(), source })?;
                let (creation_epoch, creation_stamp) =
                    state.creation.unwrap_or((Epoch::NEVER, Stamp::CREATION));
                let track = TrackState {
                    caller: self.config.worktree,
                    epoch: state.seen.epoch(),
                    creation_epoch,
                    creation_stamp,
                    walk_stamp: Stamp::from_ctime_ns(cookie),
                };
                let State { seen, verdicts, .. } = &mut *state;
                let outcome = rules::answer(&mut Inputs {
                    token,
                    state: track,
                    binding,
                    upper: &upper,
                    base: &base,
                    seen,
                    unvouched: &names,
                    verdicts,
                    external_inputs,
                    options: self.config.options,
                })?;
                match outcome {
                    Outcome::Answer(answer, stats) => {
                        logged.said = match &answer.paths {
                            Paths::Everything => Said::Everything,
                            Paths::Listed(list) if list.is_empty() => Said::Nothing,
                            Paths::Listed(list) => Said::Paths(list.len()),
                        };
                        logged.not_honoured = stats.not_honoured;
                        logged.walked = stats.walked;
                        logged.seen_added = stats.seen_added;
                        let mut bytes = Vec::new();
                        answer.encode(&mut bytes);
                        return Ok(bytes);
                    }
                    Outcome::NeedVerdicts(requests) => requests,
                }
            };
            logged.verdict_rounds += 1;
            // One stock git process for every root, with no lock held and
            // the hook off.
            let (git, env) = &self.config.git;
            let mut child = Command::new(git)
                .env_clear()
                .envs(env.iter().map(|(key, value)| (key.as_str(), value.as_os_str())))
                .current_dir(&self.config.mount)
                .args(["-c", "core.fsmonitor=false", "check-ignore", "--stdin", "-z"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|_| unreadable("git check-ignore did not start"))?;
            let mut input = Vec::new();
            for request in &requests {
                input.extend_from_slice(&request.root);
                input.push(0);
            }
            child
                .stdin
                .take()
                .ok_or_else(|| unreadable("no stdin"))?
                .write_all(&input)
                .map_err(|_| unreadable("git check-ignore did not read"))?;
            let output =
                child.wait_with_output().map_err(|_| unreadable("git check-ignore did not end"))?;
            // 0: some are ignored; 1: none is.
            if !matches!(output.status.code(), Some(0 | 1)) || !output.stderr.is_empty() {
                return Err(unreadable(&String::from_utf8_lossy(&output.stderr)));
            }
            let ignored: Vec<&[u8]> =
                output.stdout.split(|byte| *byte == 0).filter(|path| !path.is_empty()).collect();
            let mut state = self.state.lock().unwrap();
            for request in &requests {
                state.verdicts.record(request, ignored.contains(&request.root.as_slice()));
            }
        }
        Err(unreadable("three walks in a row needed verdicts"))
    }
}

/// Unmounts and removes what a test made, also when it fails.
pub(crate) struct Cleanup {
    mounts: Vec<PathBuf>,
    trees: Vec<PathBuf>,
}

impl Cleanup {
    pub(crate) fn new() -> Cleanup {
        Cleanup { mounts: Vec::new(), trees: Vec::new() }
    }

    pub(crate) fn mount(&mut self, point: &Path) {
        self.mounts.push(point.to_path_buf());
    }

    pub(crate) fn tree(&mut self, dir: &Path) {
        self.trees.push(dir.to_path_buf());
    }

    /// Unmount one registered mount now.
    pub(crate) fn unmount(&mut self, point: &Path) {
        let plain = Command::new("umount").arg(point).output();
        if !plain.is_ok_and(|output| output.status.success()) {
            let _ = Command::new("umount").arg("-l").arg(point).output();
        }
        self.mounts.retain(|mounted| mounted != point);
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for point in std::mem::take(&mut self.mounts).iter().rev() {
            self.unmount(point);
        }
        for tree in &self.trees {
            let _ = fs::remove_dir_all(tree);
        }
    }
}

/// Mount an overlay. `options` are appended to the layer options.
pub(crate) fn mount_overlay(lower: &Path, upper: &Path, work: &Path, point: &Path, options: &str) {
    let layers = format!(
        "lowerdir={},upperdir={},workdir={}{}{options}",
        lower.display(),
        upper.display(),
        work.display(),
        if options.is_empty() { "" } else { "," },
    );
    let output = Command::new("mount")
        .args(["-t", "overlay", "overlay", "-o", &layers])
        .arg(point)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "mount overlay at {}: {}",
        point.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The options of the privileged tier (architecture, section 6.1).
pub(crate) const PRIVILEGED_OPTIONS: &str = "redirect_dir=on,index=off,metacopy=off,xino=auto";

/// The options of the rootless tier: `userxattr`, no redirects, no
/// xino (`hr_worktree::mount::OverlaySpec::options`).
pub(crate) const ROOTLESS_OPTIONS: &str = "userxattr,index=off,metacopy=off,xino=off";

/// Whether this process is root of a user namespace of one identity (a
/// unprivileged user namespace): the kernel then mounts an overlay only with the rootless
/// options, and its attributes are `user.overlay.*`.
pub(crate) fn rootless() -> bool {
    hr_testkit::privilege::Namespace::detect().one_identity()
}

/// The overlay options of the tier this machine gives: the privileged
/// ones on real root, as ever, the rootless ones in a user namespace.
pub(crate) fn tier_options() -> &'static str {
    if rootless() { ROOTLESS_OPTIONS } else { PRIVILEGED_OPTIONS }
}

/// The namespace of the overlay attributes in that tier.
pub(crate) fn tier_xattrs() -> hr_track::upper::linux::XattrNamespace {
    use hr_track::upper::linux::XattrNamespace;
    if rootless() { XattrNamespace::User } else { XattrNamespace::Trusted }
}

/// A label no other test of this process uses.
pub(crate) fn unique(label: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    format!("{label}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst))
}
