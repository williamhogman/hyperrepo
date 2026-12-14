//! System call counts, from `strace`.
//!
//! The product does not count its own system calls: the harness does,
//! from outside (design document, section 9). Three forms:
//!
//! - [`Strace::count`]: a command and its children under `strace -f -c`;
//! - [`Strace::attach`]: a running process (the agent) for the length of
//!   one request;
//! - [`Strace::opendirs`]: the directories a command and its children
//!   open below one root, from `strace -f -e trace=openat`. Git's hooks
//!   are children that trace2 does not see (B-GIT-OPENDIR).
//!
//! `strace` exists on Linux only. The program is a field, so that the
//! parsers are tested everywhere against recorded output.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};

use crate::BenchError;
use crate::measure::{self, Ran};

/// The system calls that act on files, directories, descriptors and
/// mounts: what per-file work is made of. Scheduling, timing, signal and
/// memory calls are left out: a threaded process makes a different
/// number of them in every run, so a count that includes them cannot be
/// compared between two creations.
const FILE_SYSTEM_CALLS: &[&str] = &[
    "open",
    "openat",
    "openat2",
    "creat",
    "close",
    "close_range",
    "read",
    "pread64",
    "readv",
    "preadv",
    "preadv2",
    "write",
    "pwrite64",
    "writev",
    "pwritev",
    "pwritev2",
    "stat",
    "lstat",
    "fstat",
    "newfstatat",
    "statx",
    "statfs",
    "fstatfs",
    "access",
    "faccessat",
    "faccessat2",
    "readlink",
    "readlinkat",
    "getdents",
    "getdents64",
    "getcwd",
    "chdir",
    "fchdir",
    "mkdir",
    "mkdirat",
    "rmdir",
    "unlink",
    "unlinkat",
    "rename",
    "renameat",
    "renameat2",
    "link",
    "linkat",
    "symlink",
    "symlinkat",
    "mknod",
    "mknodat",
    "chmod",
    "fchmod",
    "fchmodat",
    "fchmodat2",
    "chown",
    "fchown",
    "fchownat",
    "lchown",
    "utime",
    "utimes",
    "utimensat",
    "futimesat",
    "truncate",
    "ftruncate",
    "fallocate",
    "fsync",
    "fdatasync",
    "sync_file_range",
    "syncfs",
    "copy_file_range",
    "sendfile",
    "splice",
    "lseek",
    "ioctl",
    "fcntl",
    "flock",
    "dup",
    "dup2",
    "dup3",
    "setxattr",
    "lsetxattr",
    "fsetxattr",
    "getxattr",
    "lgetxattr",
    "fgetxattr",
    "listxattr",
    "llistxattr",
    "flistxattr",
    "removexattr",
    "lremovexattr",
    "fremovexattr",
    "mount",
    "umount2",
    "move_mount",
    "open_tree",
    "mount_setattr",
    "fsopen",
    "fsconfig",
    "fsmount",
    "fspick",
];

/// Calls per system call name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyscallCounts {
    /// Calls by name.
    pub calls: BTreeMap<String, u64>,
}

impl SyscallCounts {
    /// Every call.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.calls.values().sum()
    }

    /// The calls that act on files, directories, descriptors and
    /// mounts. This is the count two creations are compared by
    /// (B-CREATE-PERFILE-OPS).
    #[must_use]
    pub fn file_system(&self) -> u64 {
        FILE_SYSTEM_CALLS.iter().map(|name| self.of(name)).sum()
    }

    /// Calls of one name.
    #[must_use]
    pub fn of(&self, name: &str) -> u64 {
        self.calls.get(name).copied().unwrap_or(0)
    }

    /// Parse the table `strace -c` writes. A line counts when it has the
    /// table's shape: a percentage, seconds, microseconds per call, the
    /// calls, optionally the errors, and the name. The `total` line is
    /// not a system call.
    #[must_use]
    pub fn parse(summary: &str) -> SyscallCounts {
        let mut calls = BTreeMap::new();
        for line in summary.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let shaped = (fields.len() == 5 || fields.len() == 6)
                && fields[0].parse::<f64>().is_ok()
                && fields[1].parse::<f64>().is_ok();
            if !shaped {
                continue;
            }
            let name = fields[fields.len() - 1];
            if let (Ok(count), false) = (fields[3].parse::<u64>(), name == "total") {
                *calls.entry(name.to_owned()).or_default() += count;
            }
        }
        SyscallCounts { calls }
    }
}

/// Count the directories opened below `root` in the output of
/// `strace -f -e trace=openat`: successful `openat` calls with
/// `O_DIRECTORY` whose path is relative (git and its hooks run at the
/// top of the worktree) or below `root`, and not inside `.git`. A call
/// whose result is on a later line (`<unfinished ...>`) counts: for a
/// budget of zero an overcount is the safe error.
#[must_use]
pub fn count_opendirs(trace: &str, root: &Path) -> u64 {
    let root = root.to_string_lossy();
    let mut count = 0;
    for line in trace.lines() {
        let Some(at) = line.find("openat(") else { continue };
        let call = &line[at..];
        if !call.contains("O_DIRECTORY") || call.contains("= -1 ") {
            continue;
        }
        let Some(path) = call.split('"').nth(1) else { continue };
        let inside = match path.strip_prefix(root.as_ref()) {
            Some(rest) => rest.is_empty() || rest.starts_with('/'),
            None => !path.starts_with('/'),
        };
        let relative = path.strip_prefix(root.as_ref()).unwrap_or(path).trim_start_matches('/');
        let in_git = relative == ".git" || relative.starts_with(".git/");
        if inside && !in_git {
            count += 1;
        }
    }
    count
}

/// The `strace` program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Strace {
    /// The program.
    pub program: PathBuf,
    /// Where summaries and traces are written.
    pub scratch: PathBuf,
}

/// A `strace` attached to a running process.
#[derive(Debug)]
pub struct Attached {
    child: Child,
    /// Kept open until the end: strace reports the detach here, and a
    /// closed pipe would kill it before it wrote its summary.
    stderr: Option<BufReader<ChildStderr>>,
    summary: PathBuf,
}

impl Strace {
    fn unsupported(&self, source: &std::io::Error) -> BenchError {
        BenchError::Unsupported(format!(
            "system call counts need strace ({}: {source})",
            self.program.display()
        ))
    }

    fn file(&self, name: &str) -> Result<PathBuf, BenchError> {
        measure::make_dir(&self.scratch)?;
        Ok(self.scratch.join(format!("{name}-{}", std::process::id())))
    }

    fn traced(&self, flags: &[&str], out: &Path, command: &Command) -> Result<Ran, BenchError> {
        let mut strace = Command::new(&self.program);
        strace.args(flags).arg("-o").arg(out).arg("--").arg(command.get_program());
        strace.args(command.get_args());
        if let Some(dir) = command.get_current_dir() {
            strace.current_dir(dir);
        }
        for (name, value) in command.get_envs() {
            match value {
                Some(value) => strace.env(name, value),
                None => strace.env_remove(name),
            };
        }
        strace.stdin(Stdio::null());
        let started = std::time::Instant::now();
        let output = strace.output().map_err(|source| self.unsupported(&source))?;
        Ok(Ran { output, wall: started.elapsed() })
    }

    fn read(path: &Path) -> Result<String, BenchError> {
        let text = std::fs::read_to_string(path).map_err(|source| BenchError::Io {
            op: "read",
            path: path.display().to_string(),
            source,
        })?;
        // The file is scratch: a leftover is not worth an error.
        let _ = std::fs::remove_file(path);
        Ok(text)
    }

    /// Run a command and its children under `strace -f -c`.
    pub fn count(&self, command: &Command) -> Result<(Ran, SyscallCounts), BenchError> {
        let out = self.file("strace-count")?;
        let ran = self.traced(&["-f", "-c"], &out, command)?;
        Ok((ran, SyscallCounts::parse(&Strace::read(&out)?)))
    }

    /// Run a command and its children and count the directories they
    /// open below `root`.
    pub fn opendirs(&self, command: &Command, root: &Path) -> Result<(Ran, u64), BenchError> {
        let out = self.file("strace-openat")?;
        let ran = self.traced(&["-f", "-qq", "-e", "trace=openat"], &out, command)?;
        Ok((ran, count_opendirs(&Strace::read(&out)?, root)))
    }

    /// Attach to a running process and all of its threads. Returns once
    /// `strace` says it is attached.
    pub fn attach(&self, pid: u32) -> Result<Attached, BenchError> {
        let summary = self.file("strace-attach")?;
        let mut child = Command::new(&self.program)
            .args(["-f", "-c", "-o"])
            .arg(&summary)
            .args(["-p", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| self.unsupported(&source))?;
        let mut stderr = child.stderr.take().map(BufReader::new);
        let mut attached = false;
        let mut line = String::new();
        while let Some(reader) = stderr.as_mut() {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(read) if read > 0 => {
                    if line.contains("attached") {
                        attached = true;
                        break;
                    }
                }
                _ => break,
            }
        }
        if attached {
            Ok(Attached { child, stderr, summary })
        } else {
            let _ = child.kill();
            let _ = child.wait();
            Err(BenchError::Unsupported(format!(
                "strace could not attach to process {pid}: {}",
                line.trim()
            )))
        }
    }
}

impl Attached {
    /// Detach and return what the process did while attached.
    pub fn finish(mut self) -> Result<SyscallCounts, BenchError> {
        // SIGINT makes strace detach and write its summary.
        let interrupted = Command::new("kill")
            .args(["-INT", &self.child.id().to_string()])
            .status()
            .is_ok_and(|status| status.success());
        if !interrupted {
            let _ = self.child.kill();
        }
        if let Some(mut stderr) = self.stderr.take() {
            let _ = stderr.read_to_end(&mut Vec::new());
        }
        if self.child.wait().is_err() || !interrupted {
            return Err(BenchError::Tool {
                tool: "strace".into(),
                detail: "the attached strace could not be stopped".into(),
            });
        }
        Ok(SyscallCounts::parse(&Strace::read(&self.summary)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What strace 6.x wrote for `strace -f -c true`, with one line
    /// added that has an error count.
    const SUMMARY: &str = "\
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ----------------
 31.44    0.000061          10         6           mmap
 20.10    0.000039          19         2         1 openat
 12.37    0.000024          24         1           execve
  0.00    0.000000           0         3           newfstatat
------ ----------- ----------- --------- --------- ----------------
100.00    0.000194          16        12         1 total
";

    #[test]
    fn the_summary_table_is_parsed() {
        let counts = SyscallCounts::parse(SUMMARY);
        assert_eq!(counts.total(), 12);
        // mmap and execve are not file-system calls; openat and
        // newfstatat are.
        assert_eq!(counts.file_system(), 5);
        let mut sorted = FILE_SYSTEM_CALLS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), FILE_SYSTEM_CALLS.len(), "a name is listed twice");
        assert_eq!((counts.of("openat"), counts.of("mmap"), counts.of("unlink")), (2, 6, 0));
        assert!(!counts.calls.contains_key("total"));
        assert_eq!(SyscallCounts::parse("strace: Process 7 attached\n").total(), 0);
    }

    #[test]
    fn directories_below_the_root_are_counted() {
        let trace = r#"
101 openat(AT_FDCWD, "src", O_RDONLY|O_NONBLOCK|O_CLOEXEC|O_DIRECTORY) = 4
101 openat(AT_FDCWD, "src/a.rs", O_RDONLY) = 5
101 openat(AT_FDCWD, ".git/refs", O_RDONLY|O_NONBLOCK|O_CLOEXEC|O_DIRECTORY) = 4
101 openat(AT_FDCWD, "missing", O_RDONLY|O_DIRECTORY) = -1 ENOENT (No such file or directory)
102 openat(AT_FDCWD, "/wt/one/docs", O_RDONLY|O_DIRECTORY <unfinished ...>
102 <... openat resumed>) = 6
102 openat(AT_FDCWD, "/wt/one", O_RDONLY|O_DIRECTORY) = 6
102 openat(AT_FDCWD, "/wt/one/.git/objects", O_RDONLY|O_DIRECTORY) = 6
102 openat(AT_FDCWD, "/wt/one-other/docs", O_RDONLY|O_DIRECTORY) = 6
102 openat(AT_FDCWD, "/usr/share/locale", O_RDONLY|O_DIRECTORY) = 7
"#;
        assert_eq!(count_opendirs(trace, Path::new("/wt/one")), 3);
        assert_eq!(count_opendirs("", Path::new("/wt/one")), 0);
    }

    #[test]
    fn a_missing_strace_is_unsupported_not_a_crash() {
        let strace = Strace {
            program: "/no/such/strace".into(),
            scratch: std::env::temp_dir().join(format!("hr-bench-strace-{}", std::process::id())),
        };
        let error = strace.count(&Command::new("true")).unwrap_err();
        assert!(matches!(error, BenchError::Unsupported(_)), "{error}");
        assert!(matches!(strace.attach(1), Err(BenchError::Unsupported(_))));
        std::fs::remove_dir_all(&strace.scratch).unwrap();
    }
}
