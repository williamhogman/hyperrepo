//! The bare mirror.
//!
//! `<state>/mirror.git`: a complete bare repository, the source of truth
//! for everything the server serves. It is written only by stock git, as
//! a subprocess: one fetch on a webhook, on a poll every
//! `service.poll_interval_ms`, and on a fetch-through when a node asks
//! for a ref or commit the mirror lacks.
//!
//! ## Refspecs
//!
//! The fetch is `git fetch --prune <upstream>` with [`FETCH_REFSPECS`]:
//! branches and tags, each into its own namespace. It must not be
//! `+refs/*:refs/*`: with `--prune` that refspec deletes every local ref
//! upstream lacks, the lease refs included, and with them the only
//! anchor of a leased commit whose branch was deleted upstream
//! [measured: git 2.53.0, 2026-11-19: after such a fetch `for-each-ref`
//! shows no `refs/hyperrepo/leases/*`; with the two refspecs below the
//! lease ref and its commit stay].
//!
//! Leased commits are pinned under [`LEASE_REF_PREFIX`]`<commit>`, a
//! namespace no fetch refspec names. Nodes fetch history from the mirror
//! by git protocol v2, lease refs included, so a leased commit reaches a
//! node mirror also after its branch is gone.
//!
//! ## Commits no ref reaches
//!
//! A commit whose branch was deleted upstream stays in the mirror as an
//! object: the server never prunes it. Stock git hands such a commit to
//! a fetch by id over protocol v2, its default [measured: git 2.56.0,
//! 2026-11-22, the test
//! `a_commit_is_served_when_stock_git_hands_it_out_of_the_mirror`], so
//! the server answers for it as for any other commit of the mirror and
//! asks no ref. What a lease ref adds is that the commit also survives
//! a `git gc` an operator runs on the mirror.
//!
//! ## Ref names
//!
//! Git takes ref names that are not UTF-8. The protocol's `ref` field
//! is a string and cannot carry one, so [`Mirror::read_refs`] leaves
//! such a ref out of the names and counts it; no name is ever made up
//! for it. Its commits are served by id like any other.
//!
//! ## How git runs
//!
//! Every call is one stock git process with an emptied environment and
//! without the user's and the system's configuration, so the same mirror
//! behaves the same on every machine. A fetch runs with
//! `--no-auto-maintenance`: no detached git process outlives a call.
//! Nothing here reads or writes the mirror in any other way.
//!
//! No git process is waited for without an end. One that has not ended
//! within its limit is stopped and the call fails with
//! [`ServerError::GitLate`]: a fetch within [`FETCH_LIMIT`] (an
//! upstream that accepts the connection and then says nothing would
//! otherwise hold the fetch, and with it every later fetch, for good),
//! any other call within [`GIT_LIMIT`]. A server that is stopping
//! ([`Mirror::interrupt`]) stops the git processes it is waiting for
//! and starts no new one.
//!
//! ## How git is stopped
//!
//! A git that writes refs holds a lock file for each, and a git that is
//! killed leaves them: every later fetch then fails on each of them
//! until someone removes them by hand [measured: git 2.56.0,
//! 2026-11-22, the round 3 verdicts of this crate: a fetch of 20,000
//! new branches killed inside its ref update left 1,691 lock files, and
//! the next fetch did not end]. Telling git to end (SIGTERM) is not
//! enough either: stock git removes the lock files it knows of, and one
//! it was creating when the signal came stays [measured: the same
//! fetch, sent SIGTERM at its first lock file, left one lock file in 9
//! of 20 runs].
//!
//! So a git is not told to end while it holds a ref lock ([`stop`]).
//! Each git runs in a process group of its own. To stop one, the group
//! is frozen (SIGSTOP) and the mirror is looked at: a frozen git
//! creates no file. If a `*.lock` file is under `refs/`, or
//! `packed-refs.lock` is there, the group goes on and is looked at
//! again a moment later: a ref update is work on this machine and ends.
//! If none is there, the group is told to end (SIGTERM) before it goes
//! on, so that git ends before it runs another instruction. A git that
//! is still there [`GIT_STOP_GRACE`] after the stop began is killed,
//! whatever it holds. The signals go to the group: a fetch over http or
//! ssh runs through helper processes, and they end with their git
//! instead of waiting on for upstream.
//!
//! What a stop can still leave: a `tmp_pack_*` file of a pack that was
//! arriving (unused bytes; nothing reads it); the lock files of a git
//! that held them for the whole grace; and, when git or the machine is
//! killed from outside, the lock files. The server does not remove
//! git's lock files itself; whether it should at start is a decision
//! that was not made. While such a file is there every stop takes the
//! whole grace: the server cannot tell it from the lock of a git that
//! is writing. Where `/bin/sh` cannot be run no signal is sent to the
//! group and the git process alone is killed.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hr_core::Oid;

use crate::ServerError;

/// The refspecs of the upstream fetch. Nothing else is fetched and
/// nothing else is pruned.
pub const FETCH_REFSPECS: [&str; 2] = ["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"];

/// The namespace of lease refs: outside every fetch refspec.
pub const LEASE_REF_PREFIX: &str = "refs/hyperrepo/leases/";

/// How long one fetch from upstream may take before it is stopped.
/// Proposed, an agent default: no measurement chose it. It must be
/// longer than the first fetch of the whole repository, which is the
/// longest fetch there is; a fetch that needs longer never ends well.
pub const FETCH_LIMIT: Duration = Duration::from_secs(30 * 60);

/// How long any other git process on the mirror may take. These read
/// or write refs and objects that are on this machine. The same number
/// as `hr-ingest` gives its git; Proposed, an agent default.
pub const GIT_LIMIT: Duration = Duration::from_secs(600);

/// How much of what git prints on standard error is kept for an error
/// message. The rest is read and dropped: git never waits for a reader
/// of its warnings.
const KEPT_STDERR: usize = 64 << 10;

/// How often a wait for git looks whether the server is stopping.
const STOP_CHECK: Duration = Duration::from_millis(100);

/// How long a git that is being stopped is given, to end a ref update
/// it is inside and then to end, before it is killed. Proposed, an
/// agent default: a fetch of 20,000 new branches by git 2.56.0,
/// stopped at its first lock file, had ended 1 s later [measured: a
/// shared Linux machine, 2026-11-22, the test
/// `a_git_stopped_while_it_updates_refs_leaves_no_lock_file`].
pub const GIT_STOP_GRACE: Duration = Duration::from_secs(10);

/// How long a git that holds a ref lock is left alone before the
/// mirror is looked at again.
const LOCK_CHECK: Duration = Duration::from_millis(20);

/// The branches and tags of the mirror, as [`Mirror::read_refs`] reads
/// them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorRefs {
    /// Every branch and tag that names a commit and whose name is
    /// UTF-8, with that commit, sorted by name.
    pub named: Vec<(String, Oid)>,
    /// Branches and tags whose names are not UTF-8: the protocol cannot
    /// name them.
    pub not_utf8: usize,
}

/// The mirror. A clone is the same mirror: [`Mirror::interrupt`] on one
/// stops the git processes of all.
#[derive(Debug, Clone)]
pub struct Mirror {
    path: PathBuf,
    upstream: String,
    git: PathBuf,
    fetch_limit: Duration,
    git_limit: Duration,
    stopping: Arc<AtomicBool>,
}

/// Which of git's two output pipes a reader thread has read to its end.
enum Pipe {
    Out,
    Err,
}

/// Send `signal` to the process group of a git this mirror started.
/// Whether the signal was sent. The shell sends it: the standard
/// library can kill one process and nothing else, and this crate has
/// no unsafe code and no dependency that sends a signal.
#[cfg(unix)]
fn signal_group(leader: u32, signal: &str) -> bool {
    Command::new("/bin/sh")
        .args(["-c", "kill -s \"$1\" -- \"-$2\"", "sh", signal, &leader.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(unix))]
fn signal_group(_leader: u32, _signal: &str) -> bool {
    false
}

/// Whether a git process holds a ref lock in the repository at
/// `git_dir`: a file whose name ends in `.lock` under `refs/` (no ref
/// has such a name), or `packed-refs.lock`. Only names are read.
fn holds_ref_lock(git_dir: &Path) -> bool {
    if git_dir.join("packed-refs.lock").exists() {
        return true;
    }
    let mut open = vec![git_dir.join("refs")];
    while let Some(dir) = open.pop() {
        // A directory that is gone again holds nothing.
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                open.push(entry.path());
            } else if entry.file_name().as_encoded_bytes().ends_with(b".lock") {
                return true;
            }
        }
    }
    false
}

/// Stop a git process that is not listened to any more, and the
/// processes it started: see "How git is stopped" in the module
/// documentation. `git_dir` is the repository the git writes, if it
/// writes one. The process is not waited for (and so its id not given
/// back) before the last signal to its group is sent.
fn stop(child: &mut Child, git_dir: Option<&Path>) {
    let group = child.id();
    let began = Instant::now();
    let mut told = false;
    while began.elapsed() < GIT_STOP_GRACE {
        match child.try_wait() {
            // Git has ended, and removed what it held.
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(_) => break,
        }
        if told {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        // Frozen, git creates no lock file while the mirror is looked
        // at; told to end before it goes on, it creates none after.
        if !signal_group(group, "STOP") {
            break;
        }
        let writing = git_dir.is_some_and(holds_ref_lock);
        if !writing {
            told = signal_group(group, "TERM");
        }
        signal_group(group, "CONT");
        if writing {
            std::thread::sleep(LOCK_CHECK);
        } else if !told {
            break;
        }
    }
    signal_group(group, "KILL");
    let _ = child.kill();
    let _ = child.wait();
}

impl Mirror {
    /// The mirror at `path`, fetching from `upstream`, with `git` from
    /// `PATH`. Does not touch the disk; [`Mirror::fetch`] initialises an
    /// absent mirror.
    #[must_use]
    pub fn new(path: &Path, upstream: &str) -> Mirror {
        Mirror {
            path: path.to_path_buf(),
            upstream: upstream.to_owned(),
            git: "git".into(),
            fetch_limit: FETCH_LIMIT,
            git_limit: GIT_LIMIT,
            stopping: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The same mirror with other limits than [`FETCH_LIMIT`] and
    /// [`GIT_LIMIT`] (`crate::server::Limits`).
    #[must_use]
    pub fn with_limits(mut self, fetch: Duration, git: Duration) -> Mirror {
        self.fetch_limit = fetch;
        self.git_limit = git;
        self
    }

    /// The server is stopping: every git process this mirror, or a
    /// clone of it, is waiting for is stopped, and no new one starts.
    /// Their calls fail with [`ServerError::Stopping`].
    pub fn interrupt(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    /// The same mirror, run with the stock git binary at `git`
    /// (`repo.git` of the configuration).
    #[must_use]
    pub fn with_git(mut self, git: &Path) -> Mirror {
        self.git = git.to_path_buf();
        self
    }

    /// The mirror's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The git binary this mirror runs: every git process of one
    /// server is this one.
    #[must_use]
    pub fn git(&self) -> &Path {
        &self.git
    }

    /// Whether the mirror was initialised.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.path.join("HEAD").is_file()
    }

    /// One fetch from upstream. Returns how many refs moved, read from
    /// stock git's porcelain output. Blocking: the caller runs it on a
    /// blocking thread. Stopped after the fetch limit ([`FETCH_LIMIT`]).
    pub fn fetch(&self) -> Result<usize, ServerError> {
        if self.upstream.is_empty() {
            return Err(ServerError::Git {
                args: "fetch".into(),
                detail: "no upstream is configured (service.upstream)".into(),
            });
        }
        if !self.exists() {
            if let Some(parent) = self.path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| ServerError::Git {
                    args: "init".into(),
                    detail: format!("create {}: {error}", parent.display()),
                })?;
            }
            let path = self.path.to_string_lossy().into_owned();
            self.run(None, &["init", "--quiet", "--bare", &path], b"")?;
        }
        let mut args =
            vec!["fetch", "--prune", "--no-tags", "--porcelain", "--no-auto-maintenance", "--"];
        args.push(&self.upstream);
        args.extend(FETCH_REFSPECS);
        let out = self.run_within(Some(&self.path), &args, b"", self.fetch_limit)?;
        parse_porcelain(&String::from_utf8_lossy(&out))
    }

    /// Every branch and tag that names a commit, with that commit: an
    /// annotated tag is peeled. Sorted by name. A ref whose name is not
    /// UTF-8 is left out ([`Mirror::read_refs`] counts those).
    pub fn refs(&self) -> Result<Vec<(String, Oid)>, ServerError> {
        Ok(self.read_refs()?.named)
    }

    /// The branches and tags of the mirror: see [`MirrorRefs`]. Git's
    /// answer is read as bytes, so that two names that differ in a byte
    /// that is not UTF-8 stay two names.
    pub fn read_refs(&self) -> Result<MirrorRefs, ServerError> {
        const FORMAT: &str =
            "--format=%(refname) %(objecttype) %(objectname) %(*objecttype) %(*objectname)";
        let out =
            self.run(Some(&self.path), &["for-each-ref", FORMAT, "refs/heads", "refs/tags"], b"")?;
        let mut refs = MirrorRefs::default();
        for line in out.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()) {
            // No ref name holds a space: the name is the first field.
            let mut fields = line.split(|byte| *byte == b' ');
            let (Some(name), Some(kind), Some(id)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let commit = if kind == b"commit" {
                Some(id)
            } else {
                match (fields.next(), fields.next()) {
                    (Some(b"commit"), Some(peeled)) => Some(peeled),
                    _ => None,
                }
            };
            let Some(commit) = commit else { continue };
            match std::str::from_utf8(name) {
                Ok(name) => {
                    let commit = String::from_utf8_lossy(commit);
                    refs.named.push((name.to_owned(), parse_oid("for-each-ref", &commit)?));
                }
                Err(_) => refs.not_utf8 += 1,
            }
        }
        refs.named.sort();
        Ok(refs)
    }

    /// For each id, whether the mirror holds a commit with it. One git
    /// process for all of them.
    pub fn commits_present(&self, commits: &[Oid]) -> Result<Vec<bool>, ServerError> {
        if commits.is_empty() || !self.exists() {
            return Ok(vec![false; commits.len()]);
        }
        let mut stdin = String::new();
        for commit in commits {
            stdin.push_str(&format!("{commit}\n"));
        }
        let out = self.run(Some(&self.path), &["cat-file", "--batch-check"], stdin.as_bytes())?;
        let text = String::from_utf8_lossy(&out);
        let present: Vec<bool> =
            text.lines().map(|line| line.split(' ').nth(1) == Some("commit")).collect();
        if present.len() != commits.len() {
            return Err(ServerError::Git {
                args: "cat-file --batch-check".into(),
                detail: format!("{} answers for {} ids", present.len(), commits.len()),
            });
        }
        Ok(present)
    }

    /// Pin and unpin several commits in one `git update-ref --stdin`
    /// transaction.
    pub fn set_lease_refs(&self, changes: &[(Oid, bool)]) -> Result<(), ServerError> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut stdin = String::new();
        for (commit, keep) in changes {
            if *keep {
                stdin.push_str(&format!("update {LEASE_REF_PREFIX}{commit} {commit}\n"));
            } else {
                stdin.push_str(&format!("delete {LEASE_REF_PREFIX}{commit}\n"));
            }
        }
        self.run(Some(&self.path), &["update-ref", "--stdin"], stdin.as_bytes()).map(|_| ())
    }

    /// The commits pinned under lease refs.
    pub fn lease_refs(&self) -> Result<Vec<Oid>, ServerError> {
        if !self.exists() {
            return Ok(Vec::new());
        }
        let out = self.run(
            Some(&self.path),
            &["for-each-ref", "--format=%(objectname)", LEASE_REF_PREFIX],
            b"",
        )?;
        String::from_utf8_lossy(&out).lines().map(|line| parse_oid("for-each-ref", line)).collect()
    }

    /// Run stock git on the mirror (or, for `init`, on nothing), feed it
    /// `stdin` and return its standard output. A non-zero exit is an
    /// error with what git printed. Stopped after [`GIT_LIMIT`].
    pub(crate) fn run(
        &self,
        git_dir: Option<&Path>,
        args: &[&str],
        stdin: &[u8],
    ) -> Result<Vec<u8>, ServerError> {
        self.run_within(git_dir, args, stdin, self.git_limit)
    }

    /// [`Mirror::run`] with the limit stated: a git that has not ended
    /// within `limit` is stopped ([`ServerError::GitLate`]), and so is
    /// one the server no longer waits for ([`ServerError::Stopping`]).
    pub(crate) fn run_within(
        &self,
        git_dir: Option<&Path>,
        args: &[&str],
        stdin: &[u8],
        limit: Duration,
    ) -> Result<Vec<u8>, ServerError> {
        let failed = |detail: String| ServerError::Git { args: args.join(" "), detail };
        if self.stopping.load(Ordering::Acquire) {
            return Err(ServerError::Stopping);
        }
        let mut command = Command::new(&self.git);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", "/nonexistent")
            .env("XDG_CONFIG_HOME", "/nonexistent")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(git_dir) = git_dir {
            command.arg("--git-dir").arg(git_dir).current_dir(git_dir);
        }
        // A process group of its own: a stop reaches git and every
        // process git started ([`stop`]).
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command
            .args(args)
            .spawn()
            .map_err(|error| failed(format!("cannot start git: {error}")))?;
        let (Some(mut input), Some(mut output), Some(mut errors)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            stop(&mut child, git_dir);
            return Err(failed("git was started without pipes".into()));
        };
        // Git answers while it reads and warns while it answers, so the
        // three pipes move at the same time: one thread feeds, one
        // drains each output, and this one keeps the time. The threads
        // own what they use, so a git that is stopped is not waited for:
        // a process it started may hold its pipes open after it.
        let fed = stdin.to_vec();
        let feeder = std::thread::spawn(move || input.write_all(&fed));
        let (sender, receiver) = mpsc::channel();
        let errors_sender = sender.clone();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let read = output.read_to_end(&mut out).map(|_| out);
            let _ = sender.send((Pipe::Out, read));
        });
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            let mut chunk = [0u8; 8192];
            let read = loop {
                match errors.read(&mut chunk) {
                    Ok(0) => break Ok(kept),
                    Ok(len) => {
                        let room = KEPT_STDERR.saturating_sub(kept.len()).min(len);
                        kept.extend_from_slice(&chunk[..room]);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => break Err(error),
                }
            };
            let _ = errors_sender.send((Pipe::Err, read));
        });

        let deadline = Instant::now() + limit;
        // Why the wait ends before git does, if it does.
        let given_up = |child: &mut Child| -> Option<ServerError> {
            if self.stopping.load(Ordering::Acquire) {
                stop(child, git_dir);
                return Some(ServerError::Stopping);
            }
            if Instant::now() >= deadline {
                stop(child, git_dir);
                return Some(ServerError::GitLate { args: args.join(" "), limit });
            }
            None
        };
        let (mut out, mut err) = (None, None);
        while out.is_none() || err.is_none() {
            let left = deadline.saturating_duration_since(Instant::now()).min(STOP_CHECK);
            match receiver.recv_timeout(left) {
                Ok((Pipe::Out, read)) => out = Some(read),
                Ok((Pipe::Err, read)) => err = Some(read),
                Err(_) => {
                    if let Some(error) = given_up(&mut child) {
                        return Err(error);
                    }
                }
            }
        }
        // Both pipes are at their end, so git has ended or is about to.
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if let Some(error) = given_up(&mut child) {
                        return Err(error);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(failed(format!("cannot wait for git: {error}"))),
            }
        };
        let (out, err) =
            (out.unwrap_or_else(|| Ok(Vec::new())), err.unwrap_or_else(|| Ok(Vec::new())));
        if !status.success() {
            let stderr = err.unwrap_or_default();
            return Err(failed(format!("{status}: {}", String::from_utf8_lossy(&stderr).trim())));
        }
        // A git that succeeded read everything it wanted; a write that
        // failed all the same is an answer that cannot be trusted.
        match feeder.join() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(failed(format!("cannot write to git: {error}"))),
            Err(_) => return Err(failed("the thread writing to git panicked".into())),
        }
        err.map_err(|error| failed(format!("cannot read what git printed as errors: {error}")))?;
        out.map_err(|error| failed(format!("cannot read from git: {error}")))
    }
}

fn parse_oid(what: &'static str, hex: &str) -> Result<Oid, ServerError> {
    hex.parse().map_err(|_| ServerError::Git {
        args: what.into(),
        detail: format!("{hex:?} is not an object id"),
    })
}

/// How many refs moved, by the output of `git fetch --porcelain`: one
/// line per ref, `<flag> <old> <new> <ref>`. `=` is a ref that did not
/// move. The names are not kept: the names the server acts on come from
/// [`Mirror::read_refs`], which reads them as bytes.
fn parse_porcelain(text: &str) -> Result<usize, ServerError> {
    let mut moved = 0usize;
    for line in text.lines() {
        // The flag is one character, a space for a fast-forward.
        let mut fields = line.get(2..).unwrap_or_default().splitn(3, ' ');
        let (Some(flag), Some(old), Some(new), Some(name)) =
            (line.get(..1), fields.next(), fields.next(), fields.next())
        else {
            return Err(ServerError::Git {
                args: "fetch --porcelain".into(),
                detail: format!("unexpected line {line:?}"),
            });
        };
        if flag == "=" {
            continue;
        }
        if flag == "!" {
            return Err(ServerError::Git {
                args: "fetch --porcelain".into(),
                detail: format!("{name} was rejected"),
            });
        }
        // A line whose ids are not ids is not a line of this format.
        parse_oid("fetch --porcelain", old)?;
        parse_oid("fetch --porcelain", new)?;
        moved += 1;
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_lines_are_counted_and_a_rejected_ref_is_an_error() {
        let a = "1111111111111111111111111111111111111111";
        let b = "2222222222222222222222222222222222222222";
        let zero = "0000000000000000000000000000000000000000";
        // A fast-forward's flag is a space, so its line starts with two.
        let text = format!(
            "  {a} {b} refs/heads/main\n* {zero} {a} refs/heads/new\n- {b} {zero} refs/heads/gone\n\
             + {a} {b} refs/heads/forced\n= {a} {a} refs/heads/same\nt {a} {b} refs/tags/v1\n"
        );
        // Five moved; the one with `=` did not.
        assert_eq!(parse_porcelain(&text).unwrap(), 5);
        assert_eq!(parse_porcelain(&format!("= {a} {a} refs/heads/same\n")).unwrap(), 0);
        assert_eq!(parse_porcelain("").unwrap(), 0);
        assert!(parse_porcelain(&format!("! {a} {b} refs/heads/main\n")).is_err());
        assert!(parse_porcelain("nonsense\n").is_err());
        assert!(parse_porcelain(&format!("  {a} nonsense refs/heads/main\n")).is_err());
    }

    /// A git that does not end is stopped at its limit, and one the
    /// server no longer waits for is stopped when the server says so.
    #[cfg(unix)]
    #[test]
    fn a_git_that_does_not_end_is_stopped() {
        let dir = hr_testkit::TempDir::new("hr-server-mirror").unwrap();
        // A program that plays git and never answers `check-attr`: it
        // becomes a sleep, so that the process that is stopped is the
        // one that holds the pipes.
        let never = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-git/attr-never"));
        let mirror = Mirror::new(&dir.path().join("mirror.git"), "upstream").with_git(never);
        let limit = Duration::from_millis(300);
        let started = Instant::now();
        let late = mirror.run_within(None, &["check-attr"], b"", limit).unwrap_err();
        assert!(matches!(&late, ServerError::GitLate { limit: stated, .. } if *stated == limit));
        assert!(started.elapsed() >= limit, "stopped after {:?}", started.elapsed());
        assert!(started.elapsed() < Duration::from_secs(60), "{:?}", started.elapsed());

        // The server stops while a git runs: the wait ends at once.
        let waiting = mirror.clone();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            waiting.run_within(None, &["check-attr"], b"", Duration::from_secs(600))
        });
        std::thread::sleep(Duration::from_millis(200));
        mirror.interrupt();
        assert!(matches!(waiter.join().unwrap(), Err(ServerError::Stopping)));
        assert!(started.elapsed() < Duration::from_secs(60), "{:?}", started.elapsed());
        // And no new git starts.
        assert!(matches!(mirror.run(None, &["--version"], b""), Err(ServerError::Stopping)));
    }

    /// A git that does not end when it is told to is killed after the
    /// grace, with the processes it started: the wait still ends.
    #[cfg(unix)]
    #[test]
    fn a_git_that_ignores_the_request_to_end_is_killed_after_the_grace() {
        let dir = hr_testkit::TempDir::new("hr-server-mirror").unwrap();
        let deaf = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-git/term-deaf"));
        let mirror = Mirror::new(&dir.path().join("mirror.git"), "upstream").with_git(deaf);
        // An argument no other process of this machine has.
        let mark = format!("hr-server-term-deaf-{}", std::process::id());
        // The program creates this file once it ignores the request. A
        // program that was told to end before it got that far (a slow
        // start: the limit runs from before the program does) ends as
        // any git does, and that try says nothing about the grace: the
        // next try gives the program twice as long.
        let deaf_file = dir.path().join("deaf");
        let mut limit = Duration::from_millis(300);
        let took = loop {
            let started = Instant::now();
            let args = [mark.as_str(), deaf_file.to_str().unwrap()];
            let late = mirror.run_within(None, &args, b"", limit).unwrap_err();
            let took = started.elapsed();
            assert!(matches!(late, ServerError::GitLate { .. }), "{late}");
            if deaf_file.exists() {
                break took;
            }
            assert!(limit < Duration::from_secs(30), "the program did not start within {limit:?}");
            println!("told to end after {limit:?}, before it ignored that: tries again");
            limit *= 2;
        };
        assert!(took >= limit + GIT_STOP_GRACE, "killed after {took:?}, inside the grace");
        assert!(took < limit + GIT_STOP_GRACE + Duration::from_secs(60), "{took:?}");
        // The process is gone, not only no longer waited for.
        #[cfg(target_os = "linux")]
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let line = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
            let line = String::from_utf8_lossy(&line).replace('\0', " ");
            let me = entry.file_name().to_string_lossy() == std::process::id().to_string();
            assert!(me || !line.contains(&mark), "left behind: {line}");
        }
    }

    /// A git that holds a ref lock is not told to end: the stop waits
    /// until the lock is gone. The program that plays git holds a lock
    /// file for as long as it is told and never ends by itself; told to
    /// end inside that time, it would leave the file.
    #[cfg(unix)]
    #[test]
    fn a_git_that_holds_a_ref_lock_is_not_told_to_end() {
        let dir = hr_testkit::TempDir::new("hr-server-mirror").unwrap();
        let holder = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-git/lock-holder"));
        let git_dir = dir.path().join("mirror.git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let mirror = Mirror::new(&git_dir, "upstream").with_git(holder);
        let lock = git_dir.join("refs/heads/held.lock");
        assert!(!holds_ref_lock(&git_dir));
        // The program creates this file once it holds the lock. The stop
        // must begin while the lock is held. It begins before the lock is
        // gone on every machine: the program holds the lock for longer
        // than the limit. Whether it begins after the lock was taken
        // depends on how fast the program starts (the limit runs from
        // before the program does): a program that was stopped before it
        // took the lock says nothing, and the next try gives it longer.
        let held_file = git_dir.join("held");
        let mut seconds = 1u64;
        let (took, hold) = loop {
            let hold = Duration::from_secs(seconds);
            let limit = hold - Duration::from_millis(700);
            let started = Instant::now();
            let args = ["update-ref", &seconds.to_string()];
            let late = mirror.run_within(Some(&git_dir), &args, b"", limit).unwrap_err();
            let took = started.elapsed();
            assert!(matches!(late, ServerError::GitLate { .. }), "{late}");
            assert!(!lock.exists(), "git was stopped while it held {}", lock.display());
            assert!(!holds_ref_lock(&git_dir));
            if held_file.exists() {
                break (took, hold);
            }
            assert!(seconds < 4, "the program did not take its lock within {limit:?}");
            println!("stopped after {limit:?}, before it took the lock: tries again");
            seconds *= 2;
        };
        // It was let go on until the lock was gone, and not for the
        // whole grace.
        assert!(took >= hold - Duration::from_millis(100), "stopped after {took:?}");
        assert!(took < GIT_STOP_GRACE, "stopped after {took:?}");
        // What counts as a ref lock, and what does not.
        for (name, held) in [
            ("refs/heads/a/b/c.lock", true),
            ("refs/hyperrepo/leases/x.lock", true),
            ("packed-refs.lock", true),
            ("refs/heads/lock", false),
            ("refs/heads/a.locked", false),
            ("config.lock", false),
            ("objects/pack/x.lock", false),
        ] {
            let file = git_dir.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, b"").unwrap();
            assert_eq!(holds_ref_lock(&git_dir), held, "{name}");
            std::fs::remove_file(&file).unwrap();
        }
    }

    #[test]
    fn no_fetch_refspec_can_prune_a_lease_ref() {
        for refspec in FETCH_REFSPECS {
            let destination = refspec.split_once(':').unwrap().1;
            let namespace = destination.trim_end_matches('*');
            assert!(namespace.len() > "refs/".len(), "{refspec} covers all of refs/");
            assert!(
                !LEASE_REF_PREFIX.starts_with(namespace),
                "{refspec} would prune {LEASE_REF_PREFIX}"
            );
        }
    }
}
