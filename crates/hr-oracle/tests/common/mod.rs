//! Shared helpers for the integration tests.
//!
//! Every test builds its own fixture repository and work directory under the
//! system temp directory and removes both when it ends, so tests can run in
//! parallel and leave nothing behind.

// Not every test binary uses every helper.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hr_oracle::compare::{Difference, first_difference, outcome_difference};
use hr_oracle::fixture::{FixtureConfig, FixtureInfo, generate};
use hr_oracle::gitenv::{GitEnv, GitOutput, RUN_CLOCK_OFFSET};
use hr_oracle::observe::{Look, ObserveConfig, observe};
use hr_oracle::ops::Op;
use hr_oracle::provider::{CommandSpec, PlainProvider, SubjectSpec};
use hr_oracle::runner::{Divergence, Plan, RunConfig, run};
use hr_oracle::tmp::TempDir;
use hr_oracle::twin::{Origin, Role, Twin};

/// A fixture repository plus a scratch area, removed on drop.
pub(crate) struct Bench {
    root: TempDir,
    pub(crate) info: FixtureInfo,
}

impl Bench {
    /// The fixture every self-test uses: small enough to keep a step cheap,
    /// large enough to have every shape the generator can act on.
    pub(crate) fn new() -> Self {
        Self::with_seed(7)
    }

    pub(crate) fn with_seed(seed: u64) -> Self {
        let root = TempDir::new("hr-oracle-test").expect("temp dir");
        let info =
            generate(&root.path().join("fixture"), &FixtureConfig { seed, files: 40, commits: 6 })
                .expect("fixture");
        Self { root, info }
    }

    pub(crate) fn source(&self) -> PathBuf {
        self.root.path().join("fixture")
    }

    /// A directory inside the scratch area. Not created.
    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// A run configuration with its own work directory named `name`.
    pub(crate) fn config(&self, name: &str, subject: SubjectSpec) -> RunConfig {
        RunConfig::new(self.source(), "main".into(), subject, self.path(name))
    }

    /// The oracle's verdict on `subject` for a fixed operation list.
    pub(crate) fn verdict(
        &self,
        name: &str,
        subject: &SubjectSpec,
        ops: &[Op],
    ) -> Option<Divergence> {
        let cfg = self.config(name, subject.clone());
        let result = run(&cfg, Plan::Replay(ops)).expect("run");
        assert_work_directory_empty(&cfg.workdir);
        result.divergence
    }

    /// A tracked, non-executable regular text file of the fixture's `main`.
    pub(crate) fn tracked_plain_file(&self) -> String {
        let env_dir = self.path("probe-env");
        let env = GitEnv::prepare(&env_dir, &self.path("")).expect("git env");
        let out = env.git_ok(&self.source(), 0, &["ls-files", "-s"]).expect("ls-files");
        let listing = out.stdout_text();
        let path = listing
            .lines()
            .filter_map(|line| {
                let (meta, path) = line.split_once('\t')?;
                (meta.starts_with("100644 ") && path.ends_with(".txt") && !path.contains(' '))
                    .then(|| path.to_owned())
            })
            .find(|path| std::fs::metadata(self.source().join(path)).is_ok_and(|m| m.len() >= 32))
            .expect("the fixture has a tracked .txt file");
        let _ = std::fs::remove_dir_all(env_dir);
        path
    }
}

/// Nothing of a finished run may be left in its work directory: not the
/// twins, not the pinned git environment. Reports go elsewhere in the tests
/// that ask for them.
pub(crate) fn assert_work_directory_empty(workdir: &Path) {
    let mut left: Vec<String> = std::fs::read_dir(workdir)
        .map(|entries| {
            entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()
        })
        .unwrap_or_default();
    left.sort();
    assert!(left.is_empty(), "left behind in {}: {left:?}", workdir.display());
}

/// The plain recipe as shell, so that a subject can be a plain checkout
/// plus one mutation.
pub(crate) const PLAIN: &str = "git init -q \"$HR_ORACLE_WORKTREE\"\n\
     cd \"$HR_ORACLE_WORKTREE\"\n\
     git fetch -q --update-head-ok \"$HR_ORACLE_SOURCE\" '+refs/heads/*:refs/heads/*' '+refs/tags/*:refs/tags/*'\n\
     git checkout -q \"$HR_ORACLE_COMMIT\" --\n";
pub(crate) const REMOVE: &str = "rm -rf \"$HR_ORACLE_WORKTREE\"";

/// A subject that is a plain checkout plus `mutation`, run in the worktree.
pub(crate) fn mutated(mutation: &str) -> SubjectSpec {
    command_subject(mutation, None, &[])
}

pub(crate) fn command_subject(
    mutation: &str,
    settle: Option<&str>,
    env: &[(&str, &str)],
) -> SubjectSpec {
    SubjectSpec::Command(CommandSpec {
        create: format!("set -e\n{PLAIN}{mutation}\n"),
        remove: REMOVE.into(),
        settle: settle.map(str::to_owned),
        env: env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<BTreeMap<_, _>>(),
        events: BTreeMap::new(),
    })
}

/// A twin pair kept alive, so that a test can ask stock git for the ground
/// truth before and after the oracle looks. `compare` and `apply` do what
/// the run loop does at an observed step, with the same public functions.
pub(crate) struct Live {
    pub(crate) env: GitEnv,
    pub(crate) reference: Twin,
    pub(crate) subject: Twin,
    step: u64,
}

impl Live {
    pub(crate) fn new(bench: &Bench, name: &str, subject: &SubjectSpec) -> Self {
        let workdir = bench.path(name);
        std::fs::create_dir_all(&workdir).expect("work dir");
        let workdir = std::fs::canonicalize(&workdir).expect("canonical work dir");
        let env = GitEnv::prepare(&workdir.join("env"), &workdir)
            .expect("git env")
            .with_clock_offset(RUN_CLOCK_OFFSET);
        let origin = Origin {
            source: std::fs::canonicalize(bench.source()).expect("source"),
            commit: "main".into(),
        };
        let reference = Twin::create(
            Role::Reference,
            Box::new(PlainProvider),
            &env,
            origin.clone(),
            &workdir.join("reference"),
            false,
        )
        .expect("reference twin");
        let subject = Twin::create(
            Role::Subject,
            subject.build(),
            &env,
            origin,
            &workdir.join("subject"),
            false,
        )
        .expect("subject twin");
        Self { env, reference, subject, step: 0 }
    }

    /// One full observation of both twins, compared as the oracle compares.
    pub(crate) fn compare(&mut self) -> Option<Difference> {
        self.subject.settle(&self.env).expect("settle");
        let cfg = ObserveConfig::default();
        let look = Look::full(self.step);
        let r = observe(&self.reference, &self.env, &look, &cfg).expect("observe reference");
        let s = observe(&self.subject, &self.env, &look, &cfg).expect("observe subject");
        first_difference(&r, &s)
    }

    /// Apply one operation to both twins and compare outcome and observation.
    pub(crate) fn apply(&mut self, op: &Op) -> Option<Difference> {
        self.step += 1;
        let r = self.reference.apply(&self.env, self.step, op).expect("apply to reference");
        let s = self.subject.apply(&self.env, self.step, op).expect("apply to subject");
        outcome_difference(&r, &s).or_else(|| self.compare())
    }

    /// Ask both twins a read-only question, without taking any lock, so that
    /// asking cannot change either twin.
    pub(crate) fn ask(&self, args: &[&str]) -> (GitOutput, GitOutput) {
        (
            self.reference.git(&self.env, self.step, args, false).expect("ask reference"),
            self.subject.git(&self.env, self.step, args, false).expect("ask subject"),
        )
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.reference.remove(&self.env);
        let _ = self.subject.remove(&self.env);
    }
}

/// Sleep until the wall clock is `millis` into a second.
pub(crate) fn sleep_until_phase(millis: u64) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock");
    let phase = u64::from(now.subsec_millis());
    let wait = if phase <= millis { millis - phase } else { 1000 - phase + millis };
    std::thread::sleep(Duration::from_millis(wait));
}
