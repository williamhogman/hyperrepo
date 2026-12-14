//! Providers: how a twin's worktree comes to exist and is torn down.
//!
//! The reference twin is always made by [`PlainProvider`]. The subject twin
//! is made by whatever is under test: `plain` for the oracle's own self-test,
//! `command` for anything that can be driven from a shell (the future
//! `hr create`, a spike prototype), or a deliberately faulty provider that
//! proves the oracle notices a defect.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, IoContext, Result};
use crate::faulty::{Fault, FaultyProvider, Injector};
use crate::gitenv::GitEnv;
use crate::tmp::remove_tree;

/// What a provider is told about the twin it serves.
#[derive(Debug, Clone, Copy)]
pub struct ProviderCtx<'a> {
    pub env: &'a GitEnv,
    /// The repository both twins are cloned from.
    pub source: &'a Path,
    /// The revision both twins start at: a branch name or a commit id.
    pub commit: &'a str,
    /// Where the worktree must appear. Does not exist before `create`.
    pub worktree: &'a Path,
    /// A private directory next to the worktree for the provider's own files.
    pub scratch: &'a Path,
}

pub trait Provider: Send + Sync + std::fmt::Debug {
    /// Create the worktree at `ctx.worktree`, checked out at `ctx.commit`.
    ///
    /// The contract is the state [`plain_checkout`] produces: every branch
    /// and tag of the source as a local ref, no remotes, no pseudo refs,
    /// HEAD at the commit. The first observation compares all of it against
    /// the reference twin.
    fn create(&mut self, ctx: &ProviderCtx<'_>) -> Result<()>;

    /// Called on the subject before each observation, for providers that
    /// want to flush or sync before their state is looked at. A provider
    /// that needs this to be correct is defective: git commands between
    /// observations run on whatever state the last operation left. Runs can
    /// turn the call off to prove a provider does not depend on it.
    fn settle(&mut self, _ctx: &ProviderCtx<'_>) -> Result<()> {
        Ok(())
    }

    /// Tear the worktree down. Must tolerate a worktree that `create` left
    /// half made.
    fn remove(&mut self, ctx: &ProviderCtx<'_>) -> Result<()>;

    /// Extra environment for every git command run in this twin.
    fn env(&self, _ctx: &ProviderCtx<'_>) -> Vec<(String, OsString)> {
        Vec::new()
    }

    /// Names of the events this provider can be asked to run between
    /// operations: a remount, an agent kill, a cache drop.
    fn events(&self) -> Vec<String> {
        Vec::new()
    }

    /// Run one of the declared events. Afterwards the worktree must still
    /// show what it showed before.
    fn event(&mut self, _ctx: &ProviderCtx<'_>, name: &str) -> Result<()> {
        Err(Error::Provider {
            provider: "subject".into(),
            message: format!("event {name:?} is not declared by this provider"),
        })
    }
}

/// The reference recipe: a plain stock checkout in its own repository.
///
/// `init` plus `fetch` instead of `clone`, so that the twin has no remote, no
/// remote-tracking refs and no hard links or alternates into the source: its
/// object store and refs are entirely its own.
pub fn plain_checkout(ctx: &ProviderCtx<'_>) -> Result<()> {
    let wt = ctx.worktree;
    std::fs::create_dir_all(wt).ctx(|| format!("create {}", wt.display()))?;
    ctx.env.git_ok(wt, 0, &["init", "-q"])?;
    let source = ctx.source.as_os_str();
    let fetch: [&std::ffi::OsStr; 6] = [
        "fetch".as_ref(),
        "-q".as_ref(),
        // HEAD names the unborn default branch, which the fetch may update.
        "--update-head-ok".as_ref(),
        source,
        "+refs/heads/*:refs/heads/*".as_ref(),
        "+refs/tags/*:refs/tags/*".as_ref(),
    ];
    ctx.env.git_ok(wt, 0, &fetch)?;
    ctx.env.git_ok(wt, 0, &["checkout", "-q", ctx.commit, "--"])?;
    Ok(())
}

/// Stock git, nothing else.
#[derive(Debug, Default)]
pub struct PlainProvider;

impl Provider for PlainProvider {
    fn create(&mut self, ctx: &ProviderCtx<'_>) -> Result<()> {
        plain_checkout(ctx)
    }

    fn remove(&mut self, ctx: &ProviderCtx<'_>) -> Result<()> {
        remove_tree(ctx.worktree).ctx(|| format!("remove {}", ctx.worktree.display()))
    }
}

/// External commands that create, settle and remove the subject worktree.
///
/// Each command is a shell snippet run by `sh -c` with the hermetic git
/// environment plus `HR_ORACLE_SOURCE`, `HR_ORACLE_COMMIT`,
/// `HR_ORACLE_WORKTREE` and `HR_ORACLE_SCRATCH`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub create: String,
    pub remove: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle: Option<String>,
    /// Extra environment for the commands and for every git command the
    /// oracle runs in the subject twin. `${HR_ORACLE_SOURCE}`,
    /// `${HR_ORACLE_COMMIT}`, `${HR_ORACLE_WORKTREE}` and
    /// `${HR_ORACLE_SCRATCH}` in a value are replaced, so that a value can
    /// name something below a directory only the run knows.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Named events: snippets the generator may run on the subject between
    /// operations. They run in the worktree.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub events: BTreeMap<String, String>,
}

impl CommandSpec {
    pub fn from_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).ctx(|| format!("read {}", path.display()))?;
        toml::from_str(&text)
            .map_err(|e| Error::Spec { path: path.to_path_buf(), message: e.to_string() })
    }

    /// The `[env]` table with the run's own paths filled in.
    fn expanded_env(&self, ctx: &ProviderCtx<'_>) -> Vec<(String, OsString)> {
        let fills: [(&str, &std::ffi::OsStr); 4] = [
            ("${HR_ORACLE_SOURCE}", ctx.source.as_os_str()),
            ("${HR_ORACLE_COMMIT}", ctx.commit.as_ref()),
            ("${HR_ORACLE_WORKTREE}", ctx.worktree.as_os_str()),
            ("${HR_ORACLE_SCRATCH}", ctx.scratch.as_os_str()),
        ];
        self.env
            .iter()
            .map(|(key, value)| {
                let mut value = value.clone();
                for (name, fill) in fills {
                    value = value.replace(name, &fill.to_string_lossy());
                }
                (key.clone(), OsString::from(value))
            })
            .collect()
    }
}

#[derive(Debug)]
pub struct CommandProvider {
    spec: CommandSpec,
}

impl CommandProvider {
    #[must_use]
    pub fn new(spec: CommandSpec) -> Self {
        Self { spec }
    }

    fn run(&self, what: &str, script: &str, cwd: &Path, ctx: &ProviderCtx<'_>) -> Result<()> {
        let mut cmd = ctx.env.command("sh", 0);
        cmd.arg("-c").arg(script).current_dir(cwd);
        cmd.env("HR_ORACLE_SOURCE", ctx.source);
        cmd.env("HR_ORACLE_COMMIT", ctx.commit);
        cmd.env("HR_ORACLE_WORKTREE", ctx.worktree);
        cmd.env("HR_ORACLE_SCRATCH", ctx.scratch);
        cmd.envs(self.spec.expanded_env(ctx));
        let out = cmd.output().ctx(|| format!("spawn sh for provider {what} command"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(Error::Provider {
                provider: "command".into(),
                message: format!(
                    "{what} command failed ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim_end()
                ),
            })
        }
    }
}

impl Provider for CommandProvider {
    fn create(&mut self, ctx: &ProviderCtx<'_>) -> Result<()> {
        self.run("create", &self.spec.create, ctx.scratch, ctx)?;
        if ctx.worktree.is_dir() {
            Ok(())
        } else {
            Err(Error::Provider {
                provider: "command".into(),
                message: format!(
                    "create command succeeded but {} is not a directory",
                    ctx.worktree.display()
                ),
            })
        }
    }

    fn settle(&mut self, ctx: &ProviderCtx<'_>) -> Result<()> {
        match &self.spec.settle {
            Some(script) => self.run("settle", script, ctx.worktree, ctx),
            None => Ok(()),
        }
    }

    fn remove(&mut self, ctx: &ProviderCtx<'_>) -> Result<()> {
        self.run("remove", &self.spec.remove, ctx.scratch, ctx)
    }

    fn env(&self, ctx: &ProviderCtx<'_>) -> Vec<(String, OsString)> {
        self.spec.expanded_env(ctx)
    }

    fn events(&self) -> Vec<String> {
        self.spec.events.keys().cloned().collect()
    }

    fn event(&mut self, ctx: &ProviderCtx<'_>, name: &str) -> Result<()> {
        let script = self.spec.events.get(name).ok_or_else(|| Error::Provider {
            provider: "command".into(),
            message: format!("event {name:?} is not declared in the provider spec"),
        })?;
        self.run(&format!("event {name}"), script, ctx.worktree, ctx)
    }
}

/// Which provider makes the subject twin. Serialized into replay files in
/// full, so that a replay does not depend on a spec file still existing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubjectSpec {
    Plain,
    Command(CommandSpec),
    Faulty { fault: Fault },
}

impl SubjectSpec {
    /// Parse the `--subject` argument: `plain`, `command:<file.toml>` or
    /// `faulty:<name>`.
    pub fn parse(arg: &str) -> Result<Self> {
        if arg == "plain" {
            return Ok(Self::Plain);
        }
        if let Some(file) = arg.strip_prefix("command:") {
            return Ok(Self::Command(CommandSpec::from_file(&PathBuf::from(file))?));
        }
        if let Some(name) = arg.strip_prefix("faulty:") {
            return Fault::parse(name).map(|fault| Self::Faulty { fault }).ok_or_else(|| {
                Error::Usage(format!(
                    "unknown fault {name:?}; known faults: {}",
                    Fault::ALL.iter().map(|f| f.name()).collect::<Vec<_>>().join(", ")
                ))
            });
        }
        Err(Error::Usage(format!(
            "unknown subject {arg:?}; expected plain, command:<file.toml> or faulty:<name>"
        )))
    }

    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Plain => "plain".into(),
            Self::Command(_) => "command".into(),
            Self::Faulty { fault } => format!("faulty:{}", fault.name()),
        }
    }

    /// A fresh provider.
    #[must_use]
    pub fn build(&self) -> Box<dyn Provider> {
        match self {
            Self::Plain => Box::new(PlainProvider),
            Self::Command(spec) => Box::new(CommandProvider::new(spec.clone())),
            Self::Faulty { fault } => Box::new(FaultyProvider::new(*fault)),
        }
    }

    /// The fault a faulty subject injects into file operations, if any.
    /// Injectors carry state (a fault fires once), so every run builds its
    /// own.
    pub(crate) fn injector(&self) -> Option<Injector> {
        match self {
            Self::Faulty { fault } => Injector::for_fault(*fault),
            Self::Plain | Self::Command(_) => None,
        }
    }

    /// Names of the events the subject declares, for the generator.
    #[must_use]
    pub fn events(&self) -> Vec<String> {
        match self {
            Self::Command(spec) => spec.events.keys().cloned().collect(),
            Self::Plain | Self::Faulty { .. } => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmp::TempDir;

    #[test]
    fn subject_arguments_parse() {
        assert_eq!(SubjectSpec::parse("plain").unwrap(), SubjectSpec::Plain);
        assert_eq!(
            SubjectSpec::parse("faulty:drop-write").unwrap(),
            SubjectSpec::Faulty { fault: Fault::DropWrite }
        );
        assert!(matches!(SubjectSpec::parse("faulty:nope"), Err(Error::Usage(_))));
        assert!(matches!(SubjectSpec::parse("bogus"), Err(Error::Usage(_))));
    }

    #[test]
    fn command_spec_parses_and_rejects_unknown_keys() {
        let spec: CommandSpec = toml::from_str(
            "create = \"mk\"\nremove = \"rm\"\nsettle = \"sync\"\n[env]\nA = \"b\"\n\
             [events]\nremount = \"umount x; mount x\"\n",
        )
        .unwrap();
        assert_eq!(spec.create, "mk");
        assert_eq!(spec.settle.as_deref(), Some("sync"));
        assert_eq!(spec.env.get("A").map(String::as_str), Some("b"));
        assert_eq!(SubjectSpec::Command(spec).events(), vec!["remount"]);
        assert!(toml::from_str::<CommandSpec>("create = \"a\"\nremove = \"b\"\nx = 1\n").is_err());
        assert!(toml::from_str::<CommandSpec>("create = \"a\"\n").is_err());
    }

    #[test]
    fn env_values_can_name_the_run_directories() {
        let tmp = TempDir::new("hr-oracle-provider").unwrap();
        let env = GitEnv::prepare(&tmp.path().join("env"), tmp.path()).unwrap();
        let ctx = ProviderCtx {
            env: &env,
            source: Path::new("/src"),
            commit: "main",
            worktree: Path::new("/w/wt"),
            scratch: Path::new("/w/scratch"),
        };
        let spec = CommandSpec {
            env: BTreeMap::from([
                ("SOCK".to_owned(), "${HR_ORACLE_SCRATCH}/ctl.sock".to_owned()),
                ("PLAIN".to_owned(), "$HOME stays".to_owned()),
                ("BOTH".to_owned(), "${HR_ORACLE_WORKTREE}:${HR_ORACLE_COMMIT}".to_owned()),
            ]),
            ..CommandSpec::default()
        };
        let got: BTreeMap<String, OsString> =
            CommandProvider::new(spec).env(&ctx).into_iter().collect();
        assert_eq!(got["SOCK"], OsString::from("/w/scratch/ctl.sock"));
        assert_eq!(got["PLAIN"], OsString::from("$HOME stays"));
        assert_eq!(got["BOTH"], OsString::from("/w/wt:main"));
    }

    #[test]
    fn subject_spec_round_trips_through_json() {
        for spec in [
            SubjectSpec::Plain,
            SubjectSpec::Faulty { fault: Fault::BlindFsmonitor },
            SubjectSpec::Command(CommandSpec {
                create: "c".into(),
                remove: "r".into(),
                ..CommandSpec::default()
            }),
        ] {
            let json = serde_json::to_string(&spec).unwrap();
            assert_eq!(serde_json::from_str::<SubjectSpec>(&json).unwrap(), spec);
        }
    }
}
