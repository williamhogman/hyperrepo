//! Stock git, for the question ingest does not answer itself.
//!
//! Ingest reads objects in process, through gix. Which paths of a commit
//! git-lfs filters (`git check-attr --source`) it leaves to the `git`
//! binary: the answer takes the whole attribute machinery
//! (`.gitattributes` in every directory, `info/attributes`,
//! `core.attributesFile`, patterns, macros, negation, precedence), and
//! those rules are git's own. The architecture judges attributes with
//! stock `git check-attr` at ingest for the same reason (section 7.6).
//! Ingest asks about every file that could be a pointer and never
//! decides itself that a path cannot have an attribute.
//!
//! Git runs with an emptied environment and without the user's and the
//! system's configuration and attribute files, so the same repository
//! gives the same answers on every machine. It runs as if the repository
//! were bare: nothing is read from, or assumed about, a work tree.
//!
//! A git process is never waited for without an end: one that has not
//! answered within the limit is stopped, and the ingest fails
//! (R-ENG-FAIL-CLOSED).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hr_core::Oid;

use crate::error::IngestError;

/// How long one git process may take to answer. Measured: git 2.56.0
/// answered for the 100,000 files of pointer length of one monorepo
/// commit in 1.2 s (three runs, a shared Linux machine, 2026-11-22; the
/// record is the round 3 evidence verdict of this crate, linked from
/// `README.md`). A process that takes ten minutes is not going to
/// answer. The limit itself is not derived from a budget (Proposed).
const ANSWER_LIMIT: Duration = Duration::from_secs(600);

/// How much of what git prints on standard error is kept for an error
/// message. The rest is read and dropped: git must never wait for a
/// reader of its warnings.
const KEPT_STDERR: usize = 64 << 10;

/// The stock git binary, pointed at one repository.
#[derive(Debug, Clone)]
pub(crate) struct StockGit {
    program: PathBuf,
    git_dir: PathBuf,
    limit: Duration,
}

/// Which of git's two output pipes a reader thread has read to its end.
enum Pipe {
    Out,
    Err,
}

/// Git with an emptied environment: no user or system configuration,
/// and no user or system attribute file (`core.attributesFile` defaults
/// to a path below the home directory).
fn hermetic(program: &Path) -> Command {
    let mut command = Command::new(program);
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
    command
}

/// Stops a git process that is not going to be listened to any more.
fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs `command`, feeds it `stdin` and returns its standard output, or
/// what went wrong with what it printed as an error. The process is
/// stopped if it has not ended within `limit`.
fn run(mut command: Command, stdin: &[u8], limit: Duration) -> Result<Vec<u8>, String> {
    let mut child = command.spawn().map_err(|error| format!("cannot start git: {error}"))?;
    let (Some(mut input), Some(mut output), Some(mut errors)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        stop(&mut child);
        return Err("git was started without pipes".to_owned());
    };
    // Git answers while it reads and warns while it answers, so the three
    // pipes move at the same time: one thread feeds, one drains each
    // output, and this one keeps the time. The threads own what they
    // use, so a git that is stopped does not have to be waited for.
    let stdin = stdin.to_vec();
    let feeder = std::thread::spawn(move || input.write_all(&stdin));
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
    let late = || format!("git did not answer within {} s and was stopped", limit.as_secs_f32());
    let (mut out, mut err) = (None, None);
    while out.is_none() || err.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(left) {
            Ok((Pipe::Out, read)) => out = Some(read),
            Ok((Pipe::Err, read)) => err = Some(read),
            Err(_) => {
                stop(&mut child);
                return Err(late());
            }
        }
    }
    // Both pipes are at their end, so git has ended or is about to.
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
            Ok(None) => {
                stop(&mut child);
                return Err(late());
            }
            Err(error) => return Err(format!("cannot wait for git: {error}")),
        }
    };
    let (out, err) = (out.unwrap_or_else(|| Ok(Vec::new())), err.unwrap_or_else(|| Ok(Vec::new())));
    if !status.success() {
        let stderr = err.unwrap_or_default();
        return Err(format!(
            "git exited with {status}: {}",
            String::from_utf8_lossy(&stderr).trim()
        ));
    }
    // A git that succeeded read everything it wanted; a write that
    // failed all the same is an answer that cannot be trusted.
    match feeder.join() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(format!("cannot write to git: {error}")),
        Err(_) => return Err("the thread writing to git panicked".to_owned()),
    }
    err.map_err(|error| format!("cannot read what git printed as errors: {error}"))?;
    out.map_err(|error| format!("cannot read from git: {error}"))
}

/// The object format of the repository at `path` as stock git names it
/// (`sha1`, `sha256`), or `None` if git does not say.
pub(crate) fn object_format(program: &Path, path: &Path) -> Option<String> {
    let mut command = hermetic(program);
    command.arg("-C").arg(path).args(["rev-parse", "--show-object-format"]);
    let out = run(command, b"", ANSWER_LIMIT).ok()?;
    let format = String::from_utf8(out).ok()?.trim().to_owned();
    (!format.is_empty()).then_some(format)
}

impl StockGit {
    /// The git binary `program` (a path, or a name to look up in the
    /// search path), pointed at the repository `git_dir`.
    pub(crate) fn new(program: &Path, git_dir: &Path) -> StockGit {
        StockGit { program: program.to_owned(), git_dir: git_dir.to_owned(), limit: ANSWER_LIMIT }
    }

    /// Runs git with `args`, feeds it `stdin` and returns its standard
    /// output, or what it printed as an error.
    fn run(&self, what: &'static str, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>, IngestError> {
        let mut command = hermetic(&self.program);
        command
            .args(["-c", "core.bare=true"])
            .arg("--git-dir")
            .arg(&self.git_dir)
            .current_dir(&self.git_dir)
            .args(args);
        run(command, stdin, self.limit).map_err(|detail| IngestError::StockGit { what, detail })
    }

    /// For each path of `paths`, whether the attributes of `commit` give
    /// it `filter=lfs`: what makes stock git hand the file to git-lfs on
    /// checkout. Attributes come from the commit's own `.gitattributes`
    /// files and from the repository (`info/attributes` and the file its
    /// own configuration names as `core.attributesFile`), nothing else.
    pub(crate) fn lfs_filtered(
        &self,
        commit: &Oid,
        paths: &[Vec<u8>],
    ) -> Result<Vec<bool>, IngestError> {
        const WHAT: &str = "git check-attr";
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut stdin = Vec::with_capacity(paths.iter().map(|path| path.len() + 1).sum());
        for path in paths {
            stdin.extend_from_slice(path);
            stdin.push(0);
        }
        let source = format!("--source={commit}");
        let out = self.run(WHAT, &["check-attr", &source, "-z", "--stdin", "filter"], &stdin)?;
        // One record per path, in the order asked: path, attribute name
        // and value, each ended by a NUL.
        let malformed = || IngestError::StockGit {
            what: WHAT,
            detail: "the output is not one record per path".to_owned(),
        };
        let mut fields = out.split(|&byte| byte == 0);
        let mut filtered = Vec::with_capacity(paths.len());
        for path in paths {
            let (Some(answered), Some(b"filter"), Some(value)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(malformed());
            };
            if answered != path.as_slice() {
                return Err(malformed());
            }
            filtered.push(value == b"lfs");
        }
        // After the last record only the empty field behind its NUL.
        if fields.next() != Some(b"") || fields.next().is_some() {
            return Err(malformed());
        }
        Ok(filtered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory under the system's temporary directory, removed when
    /// the test ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Scratch {
            let name = format!("hr-ingest-git-{}-{label}", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Scratch(path)
        }

        /// A shell script that stands in for git. A child process writes
        /// it: a file this process had open for writing could still be
        /// open in a child another test thread is starting, and then it
        /// cannot be executed ("text file busy").
        fn program(&self, body: &str) -> PathBuf {
            let path = self.0.join("fake-git");
            let mut writer = Command::new("sh")
                .args(["-c", "cat > \"$1\" && chmod +x \"$1\"", "sh"])
                .arg(&path)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let text = format!("#!/bin/sh\n{body}\n");
            writer.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
            assert!(writer.wait().unwrap().success());
            path
        }

        fn git(&self, body: &str, limit: Duration) -> StockGit {
            StockGit { program: self.program(body), git_dir: self.0.clone(), limit }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn detail(result: Result<Vec<bool>, IngestError>) -> String {
        match result {
            Err(IngestError::StockGit { what: "git check-attr", detail }) => detail,
            other => panic!("expected an error of git check-attr, got {other:?}"),
        }
    }

    /// A git that neither answers nor ends is stopped at the limit, and
    /// the call fails; it does not wait for the 30 seconds the program
    /// would take.
    #[test]
    fn a_git_that_does_not_answer_is_stopped_at_the_limit() {
        let scratch = Scratch::new("silent");
        let git = scratch.git("exec sleep 30", Duration::from_millis(300));
        let started = Instant::now();
        let said = detail(git.lfs_filtered(&Oid::ZERO, &[b"a".to_vec()]));
        assert!(said.contains("did not answer within"), "{said}");
        assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());

        // Also one that closes its pipes and stays.
        let git = scratch.git("exec sleep 30 <&- >&- 2>&-", Duration::from_millis(300));
        let started = Instant::now();
        let said = detail(git.lfs_filtered(&Oid::ZERO, &[b"a".to_vec()]));
        assert!(said.contains("did not answer within"), "{said}");
        assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    }

    /// More warnings than a pipe holds (about 300,000 bytes) do not stop
    /// the answer from being read, and of a failure's output only the
    /// first part is kept.
    #[test]
    fn warnings_are_drained_while_the_answer_is_read() {
        let scratch = Scratch::new("loud");
        let line = format!("warning: {}", "x".repeat(90));
        let loud = format!(
            "cat > /dev/null; i=0; while [ $i -lt 3000 ]; do echo '{line}' >&2; i=$((i+1)); done"
        );
        let answers = scratch.git(&format!("{loud}; printf 'a\\0filter\\0lfs\\0'"), ANSWER_LIMIT);
        assert_eq!(answers.lfs_filtered(&Oid::ZERO, &[b"a".to_vec()]).unwrap(), [true]);

        let fails = scratch.git(&format!("{loud}; exit 3"), ANSWER_LIMIT);
        let said = detail(fails.lfs_filtered(&Oid::ZERO, &[b"a".to_vec()]));
        assert!(said.contains("git exited with") && said.contains(&line), "{said:.200}");
        assert!(said.len() <= KEPT_STDERR + 100, "{} bytes kept", said.len());
    }
}
