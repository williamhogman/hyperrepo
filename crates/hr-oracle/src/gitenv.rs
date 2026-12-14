//! The hermetic git environment shared by both twins.
//!
//! Every git process the oracle starts gets an emptied environment plus the
//! variables built here, so that the user's git config, hooks, credentials
//! and locale cannot leak in, and so that identical operations produce
//! identical object ids in both twins.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::{Error, IoContext, Result};

/// Commit and tag dates are `EPOCH_BASE + clock offset + step` seconds. A
/// date per step keeps commits made at different steps distinct while both
/// twins still agree on every object id.
pub const EPOCH_BASE: u64 = 1_700_000_000;

/// Clock offset of a run. The fixture dates its commits a minute apart from
/// `EPOCH_BASE`; a run starts well after the last of them, so that a commit
/// made by a run is never older than its fixture parent. For a source other
/// than the fixture nothing guarantees that order.
pub const RUN_CLOCK_OFFSET: u64 = 50_000_000;

/// The oldest git the observations work with: `for-each-ref
/// --include-root-refs` arrived in 2.45.
pub const MIN_GIT_VERSION: (u32, u32) = (2, 45);

/// Eleven and a half days: longer than any git command of any run.
const PROGRESS_DELAY_SECONDS: &str = "1000000";

/// The pinned global configuration. Each key is here because leaving it to
/// the default would let something other than the operation list decide an
/// observation. `README.md` lists the reason for every pin.
const GITCONFIG: &str = "\
[user]
\tname = Hyperrepo Oracle
\temail = oracle@hyperrepo.invalid
[init]
\tdefaultBranch = main
\ttemplateDir = @TEMPLATE@
[core]
\tautocrlf = false
\tfsmonitor = false
\tuntrackedCache = false
\tabbrev = 12
\teditor = true
\tpager = cat
[gc]
\tauto = 0
[maintenance]
\tauto = false
[commit]
\tgpgSign = false
[tag]
\tgpgSign = false
[advice]
\tstatusUoption = false
\tresetNoRefresh = false
\tstatusAheadBehind = false
[color]
\tui = false
[rerere]
\tenabled = false
[sequence]
\teditor = true
";

/// Captured result of one git process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutput {
    /// Exit code, or `-(signal)` when the process was killed by a signal.
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl GitOutput {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.code == 0
    }

    #[must_use]
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim_end().to_owned()
    }
}

/// Environment for git processes. Cheap to clone; the files it points at live
/// in the run's work directory.
#[derive(Debug, Clone)]
pub struct GitEnv {
    git_bin: OsString,
    vars: Vec<(String, OsString)>,
    clock_offset: u64,
}

impl GitEnv {
    /// Write the pinned config under `dir` and build the variable set.
    ///
    /// `ceiling` stops git's search for a repository: a git command run in a
    /// directory below it never discovers a repository at or above it. The
    /// oracle runs git in directories that are supposed to be worktrees; if
    /// one is not, git must fail there instead of walking up into whatever
    /// repository happens to contain the work directory.
    pub fn prepare(dir: &Path, ceiling: &Path) -> Result<Self> {
        Self::prepare_with(dir, ceiling, None)
    }

    /// As [`GitEnv::prepare`], with the git program to run. `None` means
    /// `git` from `PATH`. The caller decides: the library reads no
    /// environment variable of its own.
    pub fn prepare_with(dir: &Path, ceiling: &Path, git: Option<&Path>) -> Result<Self> {
        let home = dir.join("home");
        let template = dir.join("template");
        std::fs::create_dir_all(&home).ctx(|| format!("create {}", home.display()))?;
        // An empty template directory: no sample hooks, no info/exclude.
        std::fs::create_dir_all(&template).ctx(|| format!("create {}", template.display()))?;
        let config = dir.join("gitconfig");
        // Quoted, so that a path with spaces or a `#` survives config parsing.
        let quoted = template.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
        let text = GITCONFIG.replace("@TEMPLATE@", &format!("\"{quoted}\""));
        std::fs::write(&config, text).ctx(|| format!("write {}", config.display()))?;

        // PATH is the one inherited variable: git must be found, and git
        // itself needs sh and its helpers.
        let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        let git_bin =
            resolve_program(&git.map_or_else(|| "git".into(), |g| g.as_os_str().to_owned()), &path);
        let mut vars: Vec<(String, OsString)> = vec![
            ("PATH".into(), path),
            ("HOME".into(), home.clone().into_os_string()),
            ("XDG_CONFIG_HOME".into(), home.join(".config").into_os_string()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_CONFIG_SYSTEM".into(), "/dev/null".into()),
            ("GIT_CONFIG_GLOBAL".into(), config.into_os_string()),
            ("GIT_ATTR_NOSYSTEM".into(), "1".into()),
            ("GIT_CEILING_DIRECTORIES".into(), ceiling.as_os_str().to_owned()),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("GIT_EDITOR".into(), "true".into()),
            ("GIT_SEQUENCE_EDITOR".into(), "true".into()),
            ("GIT_PAGER".into(), "cat".into()),
            // Git shows "Updating files: 42%" on stderr once an operation has
            // run for this many seconds, terminal or not. Whether it does,
            // and with which percentages, depends on how loaded the machine
            // is. A delay no run will ever reach turns that output off.
            ("GIT_PROGRESS_DELAY".into(), PROGRESS_DELAY_SECONDS.into()),
            ("LC_ALL".into(), "C".into()),
            ("LANG".into(), "C".into()),
            ("TZ".into(), "UTC".into()),
        ];
        for who in ["AUTHOR", "COMMITTER"] {
            vars.push((format!("GIT_{who}_NAME"), "Hyperrepo Oracle".into()));
            vars.push((format!("GIT_{who}_EMAIL"), "oracle@hyperrepo.invalid".into()));
        }
        Ok(Self { git_bin, vars, clock_offset: 0 })
    }

    /// The same environment with every date moved by `seconds`.
    #[must_use]
    pub fn with_clock_offset(mut self, seconds: u64) -> Self {
        self.clock_offset = seconds;
        self
    }

    /// The git program every command of this environment runs.
    #[must_use]
    pub fn git_program(&self) -> &std::ffi::OsStr {
        &self.git_bin
    }

    /// Refuse a git that the observation commands do not work with. An old
    /// git would fail the same way in both twins, and a comparison of two
    /// failures compares nothing.
    pub fn require_supported_git(&self, cwd: &Path) -> Result<()> {
        let out = self.git(cwd, 0, &["version"], &[])?;
        let text = out.stdout_text();
        let version = parse_git_version(&text).ok_or_else(|| {
            Error::Environment(format!(
                "cannot read the version of {}: {text:?} {}",
                self.git_bin.to_string_lossy(),
                String::from_utf8_lossy(&out.stderr).trim_end()
            ))
        })?;
        if version < MIN_GIT_VERSION {
            return Err(Error::Environment(format!(
                "{} is git {}.{}; the oracle needs {}.{} or newer",
                self.git_bin.to_string_lossy(),
                version.0,
                version.1,
                MIN_GIT_VERSION.0,
                MIN_GIT_VERSION.1
            )));
        }
        Ok(())
    }

    /// The variables every process of a run gets, dates for `step` included.
    /// Provider commands use this too, so that a provider that calls git sees
    /// the same configuration as the reference twin.
    #[must_use]
    pub fn vars(&self, step: u64) -> Vec<(String, OsString)> {
        let date: OsString = format!("@{} +0000", EPOCH_BASE + self.clock_offset + step).into();
        let mut vars = self.vars.clone();
        vars.push(("GIT_AUTHOR_DATE".into(), date.clone()));
        vars.push(("GIT_COMMITTER_DATE".into(), date));
        vars
    }

    /// A command with an emptied environment plus the hermetic variables.
    #[must_use]
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>, step: u64) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear();
        cmd.envs(self.vars(step));
        cmd.stdin(Stdio::null());
        cmd
    }

    /// Run git in `cwd` and capture its output. A non-zero exit is not an
    /// error here: exit codes are observations.
    pub fn git<S: AsRef<std::ffi::OsStr>>(
        &self,
        cwd: &Path,
        step: u64,
        args: &[S],
        extra_env: &[(String, OsString)],
    ) -> Result<GitOutput> {
        let mut cmd = self.command(&self.git_bin, step);
        cmd.current_dir(cwd).args(args);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().ctx(|| format!("spawn git in {}", cwd.display()))?;
        let code = out.status.code().unwrap_or_else(|| {
            use std::os::unix::process::ExitStatusExt;
            -out.status.signal().unwrap_or(1)
        });
        Ok(GitOutput { code, stdout: out.stdout, stderr: out.stderr })
    }

    /// Run git and turn a non-zero exit into an error. For setup steps whose
    /// failure means the environment is broken, not that the twins diverge.
    pub fn git_ok<S: AsRef<std::ffi::OsStr>>(
        &self,
        cwd: &Path,
        step: u64,
        args: &[S],
    ) -> Result<GitOutput> {
        let out = self.git(cwd, step, args, &[])?;
        if out.ok() {
            Ok(out)
        } else {
            Err(Error::Git {
                args: args
                    .iter()
                    .map(|a| a.as_ref().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join(" "),
                cwd: cwd.to_path_buf(),
                code: out.code,
                stderr: String::from_utf8_lossy(&out.stderr).trim_end().to_owned(),
            })
        }
    }
}

/// `(major, minor)` of a `git version` line such as `git version 2.53.0`.
fn parse_git_version(text: &str) -> Option<(u32, u32)> {
    let rest = text.lines().next()?.strip_prefix("git version ")?;
    let mut parts = rest.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor: String = parts.next()?.chars().take_while(char::is_ascii_digit).collect();
    Some((major, minor.parse().ok()?))
}

/// Find `program` on `path` and return its absolute location.
///
/// Both twins must run the same binary, so it is resolved once. It also
/// makes process creation cheaper: with an absolute program path the
/// standard library can use `posix_spawn` instead of `fork` and `exec`, and
/// the oracle starts tens of thousands of git processes per run.
fn resolve_program(program: &OsString, path: &OsString) -> OsString {
    use std::os::unix::fs::PermissionsExt;
    if Path::new(program).components().count() > 1 {
        return program.clone();
    }
    std::env::split_paths(path)
        .map(|dir| dir.join(program))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        // Not found: let the spawn fail with the usual error.
        .map_or_else(|| program.clone(), PathBuf::into_os_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmp::TempDir;

    #[test]
    fn git_versions_parse_and_old_ones_are_refused() {
        assert_eq!(parse_git_version("git version 2.53.0"), Some((2, 53)));
        assert_eq!(parse_git_version("git version 2.45.rc1"), Some((2, 45)));
        assert_eq!(parse_git_version("git version 2.39.5 (Apple Git-154)"), Some((2, 39)));
        assert_eq!(parse_git_version("hg 6"), None);
        assert!(
            (2, 44) < MIN_GIT_VERSION && (2, 45) >= MIN_GIT_VERSION && (3, 0) > MIN_GIT_VERSION
        );

        let tmp = TempDir::new("hr-oracle-gitenv").unwrap();
        let env = GitEnv::prepare(&tmp.path().join("env"), tmp.path()).unwrap();
        env.require_supported_git(tmp.path()).unwrap();

        // A program that is not git at all.
        let fake = tmp.path().join("fake-git");
        std::fs::write(&fake, "#!/bin/sh\necho 'git version 2.30.1'\n").unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let old = GitEnv::prepare_with(&tmp.path().join("env2"), tmp.path(), Some(&fake)).unwrap();
        let err = old.require_supported_git(tmp.path()).unwrap_err().to_string();
        assert!(err.contains("2.30") && err.contains("2.45"), "{err}");
    }

    #[test]
    fn git_sees_only_the_pinned_configuration() {
        let tmp = TempDir::new("hr-oracle-gitenv").unwrap();
        let env = GitEnv::prepare(&tmp.path().join("env"), tmp.path()).unwrap();
        // Outside any repository, every setting git knows must come from the
        // pinned file: nothing from the system, nothing from the user.
        let out = env.git_ok(tmp.path(), 0, &["config", "--list", "--show-origin"]).unwrap();
        let listing = out.stdout_text();
        let pinned = format!("file:{}", tmp.path().join("env/gitconfig").display());
        assert!(!listing.is_empty());
        for line in listing.lines() {
            assert!(line.starts_with(&pinned), "setting from outside the pinned file: {line}");
        }
        for (key, value) in [
            ("core.abbrev", "12"),
            ("core.fsmonitor", "false"),
            ("gc.auto", "0"),
            ("advice.statusuoption", "false"),
            ("advice.resetnorefresh", "false"),
            ("init.defaultbranch", "main"),
        ] {
            assert!(listing.contains(&format!("\t{key}={value}")), "{key} not pinned:\n{listing}");
        }
    }

    #[test]
    fn environment_is_emptied_and_pinned() {
        let tmp = TempDir::new("hr-oracle-gitenv").unwrap();
        let env = GitEnv::prepare(&tmp.path().join("env"), tmp.path()).unwrap();
        let vars = env.vars(5);
        let get = |name: &str| {
            vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.to_string_lossy().into_owned())
        };
        assert_eq!(get("GIT_AUTHOR_DATE").as_deref(), Some("@1700000005 +0000"));
        let later = env.clone().with_clock_offset(RUN_CLOCK_OFFSET).vars(5);
        let date = later.iter().find(|(k, _)| k == "GIT_COMMITTER_DATE").map(|(_, v)| v.clone());
        assert_eq!(date, Some("@1750000005 +0000".into()));
        assert_eq!(get("GIT_COMMITTER_DATE"), get("GIT_AUTHOR_DATE"));
        assert_eq!(get("GIT_PROGRESS_DELAY").as_deref(), Some(PROGRESS_DELAY_SECONDS));
        assert_eq!(get("GIT_CEILING_DIRECTORIES"), Some(tmp.path().to_string_lossy().into_owned()));
        assert_eq!(get("GIT_CONFIG_NOSYSTEM").as_deref(), Some("1"));

        // A variable of the calling process must not reach git.
        let mut cmd = env.command("sh", 0);
        cmd.args(["-c", "echo \"${CARGO_MANIFEST_DIR:-unset}:${HOME}\""]);
        let out = String::from_utf8(cmd.output().unwrap().stdout).unwrap();
        assert_eq!(out.trim(), format!("unset:{}", tmp.path().join("env/home").display()));
    }

    #[test]
    fn git_does_not_look_above_the_ceiling() {
        let outer = TempDir::new("hr-oracle-ceiling").unwrap();
        let above = outer.path().parent().unwrap();
        let open = GitEnv::prepare(&outer.path().join("env"), above).unwrap();
        open.git_ok(outer.path(), 0, &["init", "-q"]).unwrap();
        let work = outer.path().join("work");
        let inner = work.join("not-a-repo");
        std::fs::create_dir_all(&inner).unwrap();
        // With the ceiling above the repository, git finds it from below.
        assert!(open.git(&inner, 0, &["rev-parse", "--git-dir"], &[]).unwrap().ok());
        // With the ceiling at the work directory, as in a run, it must not:
        // a directory that is not a worktree is an error, not an invitation
        // to operate on whatever repository contains it.
        let fenced = GitEnv::prepare(&work.join("env"), &work).unwrap();
        assert!(!fenced.git(&inner, 0, &["rev-parse", "--git-dir"], &[]).unwrap().ok());
        // The ceiling directory itself is fenced off too.
        let at = GitEnv::prepare(&work.join("env2"), outer.path()).unwrap();
        assert!(!at.git(&inner, 0, &["rev-parse", "--git-dir"], &[]).unwrap().ok());
    }
}
