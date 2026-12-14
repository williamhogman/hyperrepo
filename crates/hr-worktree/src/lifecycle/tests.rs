//! The lifecycle over `FakeMounter`, a fake git and `ManualClock`:
//! every step, every rollback, every crash state.
//!
//! A crash is a panic at a named point between two steps: an unwinding
//! panic runs no rollback, as a killed process runs none. What follows a
//! crash is a new `Lifecycle` over the same directories and the same
//! `FakeMounter`, which stands for the kernel's mount table and outlives
//! the agent.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hr_api::control::{Severity, WorktreeRef};
use hr_api::event::{MemorySink, step};
use hr_api::{Config, event};
use hr_common::clock::Clock;
use hr_common::error::Classify;
use hr_common::{
    Counter, Counters, ManualClock, Slot, SnapshotId, Tier, Token, View, WorktreeId, WorktreeState,
};
use hr_core::{Mode, Oid, TreeEntryRef};
use hr_index::Index;
use hr_store::{RecordBuilder, TreeStore, TreeView};

use super::*;
use crate::doctor;
use crate::git::ScriptedGit;
use crate::mount::FakeMounter;

/// What a test makes an operation do at a checkpoint.
#[derive(Debug, Clone, Copy)]
pub(super) enum Injected {
    /// Stop as a killed process stops.
    Crash(&'static str),
    /// Fail with an error.
    Fail(&'static str),
}

/// The checkpoint of a test build.
pub(super) fn checkpoint(lifecycle: &Lifecycle, at: &'static str) -> Result<(), WorktreeError> {
    let injected = *lifecycle.injected.lock().unwrap();
    match injected {
        Some(Injected::Crash(point)) if point == at => panic!("crash point {at}"),
        Some(Injected::Fail(point)) if point == at => Err(WorktreeError::Io {
            op: "pass",
            path: at.to_owned(),
            source: std::io::Error::other("injected failure"),
        }),
        _ => Ok(()),
    }
}

/// A git that answers by what is asked: the first rule whose text is in
/// the joined arguments, or an empty success. Records every call.
#[derive(Debug, Default)]
struct RuleGit {
    rules: Mutex<Vec<(String, GitOutput)>>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl RuleGit {
    /// Answer every call whose joined arguments contain `pattern`.
    /// A later rule for the same pattern replaces the earlier one.
    fn on(&self, pattern: &str, code: i32, stdout: &str, stderr: &str) {
        let output = GitOutput {
            code: Some(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };
        let mut rules = self.rules.lock().unwrap();
        rules.retain(|(known, _)| known != pattern);
        rules.push((pattern.to_owned(), output));
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }

    fn called(&self, pattern: &str) -> usize {
        self.calls().iter().filter(|call| call.join(" ").contains(pattern)).count()
    }
}

impl GitRunner for RuleGit {
    fn run(&self, call: &GitCall<'_>) -> Result<GitOutput, GitError> {
        let args: Vec<String> = call.args.iter().map(|arg| (*arg).to_owned()).collect();
        let joined = args.join(" ");
        self.calls.lock().unwrap().push(args);
        let rules = self.rules.lock().unwrap();
        Ok(rules
            .iter()
            .find(|(pattern, _)| joined.contains(pattern))
            .map_or(GitOutput { code: Some(0), stdout: Vec::new(), stderr: Vec::new() }, |rule| {
                rule.1.clone()
            }))
    }
}

/// Change times of a clock with a coarse tick: a change time is the
/// manual clock's time rounded down to the tick, a path keeps the time
/// of its first reading, and a sleep moves the clock.
#[derive(Debug)]
struct TickStamps {
    clock: Arc<ManualClock>,
    tick: u64,
    /// Whether a sleep lets time pass.
    sleeps: bool,
    /// The time that passes before a touch: the work between what
    /// creation wrote and its stamp.
    work_ns: u64,
    seen: Mutex<HashMap<PathBuf, u64>>,
}

impl StampSource for TickStamps {
    fn touch(&self, _cookie: &Path) -> std::io::Result<u64> {
        self.clock.advance(self.work_ns);
        Ok(self.clock.realtime_ns() / self.tick * self.tick)
    }

    fn ctime_ns(&self, path: &Path) -> std::io::Result<u64> {
        let now = self.clock.realtime_ns() / self.tick * self.tick;
        Ok(*self.seen.lock().unwrap().entry(path.to_path_buf()).or_insert(now))
    }

    fn sleep(&self, ns: u64) {
        if self.sleeps {
            self.clock.advance(ns);
        }
    }
}

/// One volume with its fakes. A lifecycle made from it is "a process";
/// the fakes are what outlives one.
struct Fixture {
    dir: PathBuf,
    config: Config,
    mounter: Arc<FakeMounter>,
    git: Arc<RuleGit>,
    clock: Arc<ManualClock>,
    counters: Arc<Counters>,
    events: Arc<MemorySink>,
    trees: Arc<TreeStore>,
    view: View,
    commit: Oid,
    root_tree: Oid,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn blob(byte: u8) -> Oid {
    Oid::from_bytes([byte; 20])
}

/// Add a tree whose entries are given in git tree order; its oid is
/// what git would give it.
fn put_tree(batch: &mut hr_store::TreeBatch<'_>, entries: &[(&str, Mode, Oid, u64)]) -> Oid {
    let refs = || {
        entries.iter().map(|(name, mode, oid, size)| {
            TreeEntryRef::new(name.as_bytes(), *mode, *oid, *size, None).unwrap()
        })
    };
    let mut builder = RecordBuilder::new();
    for entry in refs() {
        builder.push(&entry).unwrap();
    }
    let bytes = builder.finish(&Oid::ZERO).unwrap().to_vec();
    let oid = TreeView::parse(&bytes).unwrap().git_tree_oid().unwrap();
    batch.add_entries(&oid, refs()).unwrap();
    oid
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!("hr-worktree-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The temporary directory may be behind a symlink.
        let dir = dir.canonicalize().unwrap();
        let meta = std::fs::metadata(&dir).unwrap();
        let view = View { contract: 1, uid: meta.uid(), gid: meta.gid() };

        let mut config = Config::default();
        // The repository's owner: the default where every owner exists,
        // the one owner in a user namespace of one identity.
        (config.repo.owner_uid, config.repo.owner_gid) =
            hr_testkit::privilege::owner_here((config.repo.owner_uid, config.repo.owner_gid));
        config.node.state_dir = dir.join("node");
        config.node.run_dir = dir.join("run");
        config.node.slot_root = dir.join("wt");
        config.node.bin_dir = dir.join("bin");
        config.volume.path = dir.join("volume");
        // The node mirror, as far as doctor looks at it.
        std::fs::create_dir_all(config.node_layout().mirror().join("objects")).unwrap();

        // The node store's writer is snapfs; the lifecycle reads beside
        // it.
        let store = config.node_layout().trees();
        let writer = TreeStore::open(&store).unwrap();
        let mut batch = writer.batch().unwrap();
        let deep = put_tree(&mut batch, &[("y", Mode::Regular, blob(4), 2)]);
        let a = put_tree(&mut batch, &[("x.txt", Mode::Regular, blob(2), 7)]);
        let b = put_tree(
            &mut batch,
            &[("c", Mode::Tree, deep, 0), ("run", Mode::Executable, blob(3), 9)],
        );
        let root_tree = put_tree(
            &mut batch,
            &[
                ("README.md", Mode::Regular, blob(1), 5),
                ("a", Mode::Tree, a, 0),
                ("b", Mode::Tree, b, 0),
                ("link", Mode::Symlink, blob(5), 1),
            ],
        );
        batch.commit().unwrap();
        drop(writer);

        Fixture {
            trees: Arc::new(TreeStore::open_read_only(&store).unwrap()),
            dir,
            config,
            mounter: Arc::new(FakeMounter::new()),
            git: Arc::new(RuleGit::default()),
            // Not on a tick boundary of any tick a test uses.
            clock: Arc::new(ManualClock::new(1_700_000_000_003_500_000, 60_000_000_000)),
            counters: Arc::new(Counters::new()),
            events: Arc::new(MemorySink::default()),
            view,
            commit: Oid::from_bytes([0xee; 20]),
            root_tree,
        }
    }

    /// A new process over the same volume and the same kernel.
    fn lifecycle(&self) -> Lifecycle {
        Lifecycle::new(Deps {
            config: self.config.clone(),
            mounter: self.mounter.clone(),
            git: self.git.clone(),
            trees: self.trees.clone(),
            clock: self.clock.clone(),
            counters: self.counters.clone(),
            events: self.events.clone(),
        })
    }

    fn spec(&self) -> CreateSpec {
        CreateSpec {
            tier: Tier::Privileged,
            snapshot: SnapshotId { view: self.view, commit: self.commit },
            root_tree: self.root_tree,
            branch: None,
            name: None,
            link: None,
        }
    }

    fn named(&self, name: &str) -> CreateSpec {
        CreateSpec { name: Some(name.to_owned()), ..self.spec() }
    }

    fn slot_path(&self, number: u16) -> PathBuf {
        Slot::new(number).unwrap().path(&self.config.node.slot_root)
    }

    fn volume(&self) -> VolumeLayout {
        VolumeLayout::of_volume(&self.config.volume.path)
    }

    fn record_on_disk(&self, id: WorktreeId) -> Option<Record> {
        std::fs::read(self.volume().record(id)).ok().map(|bytes| Record::decode(&bytes).unwrap())
    }

    /// A file in a worktree's upper: what a user's write leaves there.
    fn write_work(&self, id: WorktreeId, path: &str) {
        let file = self.volume().upper(id).join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"work").unwrap();
    }

    /// Let time pass after the work in a worktree's upper, as the file
    /// system that holds it tells time: return once a change time
    /// given there is later than every change time in the upper by
    /// more than the slack of a guard's stamp. A removal's guard takes
    /// such a time for its stamp, and no later one is earlier, so the
    /// reap finds the work older than the guard.
    ///
    /// A sleep of 2 ms did not say that. In a build of the crash table
    /// that printed the times, the guard's stamp was less than the
    /// slack past the work in one row of each of the 15 runs of 600
    /// that failed; the smallest distance was 2.5 us [measured: Linux
    /// 7.0, 1000 ticks a second, the rig, 2026-11-22,
    /// rootless user-namespace test runs]. Why
    /// the kernel gave the stamp a time that far behind the clock is
    /// not established.
    fn work_is_past(&self, id: WorktreeId) {
        fn latest(dir: &Path) -> u64 {
            let mut newest = FileStamps.ctime_ns(dir).unwrap();
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                newest = newest.max(if entry.file_type().unwrap().is_dir() {
                    latest(&entry.path())
                } else {
                    FileStamps.ctime_ns(&entry.path()).unwrap()
                });
            }
            newest
        }
        let needed = latest(&self.volume().upper(id)) + hr_track::judge::STAMP_SLACK_NS + 2;
        let probe = self.dir.join("time-passes");
        let started = std::time::Instant::now();
        while FileStamps.touch(&probe).unwrap() < needed {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "the change times of {} did not move in 10 s",
                self.dir.display()
            );
            std::thread::sleep(std::time::Duration::from_micros(500));
        }
    }

    fn mounted(&self, number: u16) -> bool {
        self.mounter.mounted(&self.slot_path(number)).unwrap().is_some()
    }

    fn hold_mounted(&self, id: WorktreeId) -> bool {
        self.mounter.mounted(&self.config.run_layout().hold(id)).unwrap().is_some()
    }

    /// Nothing of a worktree is left on the volume.
    fn assert_gone(&self, id: WorktreeId) {
        assert!(!self.volume().worktree(id).exists(), "wt/{id} is left");
        assert!(!self.volume().gitdir(id).exists(), "the gitdir of {id} is left");
    }
}

/// Run `operation` with a crash at `at`; it must crash there.
fn crash<T>(lifecycle: &Lifecycle, at: &'static str, operation: impl FnOnce(&Lifecycle) -> T) {
    *lifecycle.injected.lock().unwrap() = Some(Injected::Crash(at));
    let outcome = catch_unwind(AssertUnwindSafe(|| operation(lifecycle)));
    assert!(outcome.is_err(), "no crash at {at}");
}

/// Run `operation` with a failure at `at`.
fn fail<T>(lifecycle: &Lifecycle, at: &'static str, operation: impl FnOnce(&Lifecycle) -> T) -> T {
    *lifecycle.injected.lock().unwrap() = Some(Injected::Fail(at));
    let outcome = operation(lifecycle);
    *lifecycle.injected.lock().unwrap() = None;
    outcome
}

fn code<T: std::fmt::Debug>(result: Result<T, WorktreeError>) -> &'static str {
    result.unwrap_err().code()
}

const CREATE_POINTS: [&str; 5] =
    ["create.upper", "create.gitdir", "create.mount", "create.index", "create.live"];

#[test]
fn create_makes_a_worktree_in_six_steps() {
    let fixture = Fixture::new("create");
    let lifecycle = fixture.lifecycle();
    let loaded = lifecycle.load().unwrap();
    assert!(loaded.records.is_empty() && loaded.reaps.is_empty() && loaded.new_attach);
    assert_ne!(loaded.attach, 0);
    let git_calls_at_load = fixture.git.calls().len();

    let link = fixture.dir.join("my-worktree");
    let spec = CreateSpec { link: Some(link.clone()), ..fixture.named("first") };
    let created = lifecycle.create(&spec).unwrap();
    let record = &created.record;
    let id = record.id;
    assert_eq!(record.state, WorktreeState::Live);
    assert_eq!(record.slot, Slot::new(0));
    assert_eq!(
        (record.base, record.root_tree, record.view),
        (fixture.commit, fixture.root_tree, fixture.view)
    );
    assert!(record.creation_epoch.is_issuable());
    assert_eq!(record.attach_stamp, Some(record.creation_stamp));
    assert_eq!(fixture.record_on_disk(id).as_ref(), Some(record));
    assert!(!created.template_hit);
    let names: Vec<&str> = created.steps.iter().map(|step| step.name.as_str()).collect();
    assert_eq!(names, [step::UPPER, step::GITDIR, step::MOUNT, step::INDEX, step::REPLY]);

    // The upper: the `.git` file and one empty directory per top-level
    // directory of the snapshot, with the contract's mode and time.
    let volume = fixture.volume();
    let upper = volume.upper(id);
    let mut entries: Vec<String> = std::fs::read_dir(&upper)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    entries.sort();
    assert_eq!(entries, [".git", "a", "b"]);
    let trees = fixture.trees.snapshot();
    for name in ["a", "b"] {
        let entry = trees.lookup(&fixture.root_tree, name.as_bytes()).unwrap().unwrap();
        let meta = std::fs::metadata(upper.join(name)).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o755, "{name}");
        assert_eq!(meta.mtime(), hr_core::clean_mtime(entry.oid()), "{name}");
        assert_eq!(std::fs::read_dir(upper.join(name)).unwrap().count(), 0, "{name}");
    }
    assert!(volume.work(id).is_dir() && volume.seen(id).is_file() && volume.cookie(id).is_file());

    // The gitdir and the index.
    let gitdir = volume.gitdir(id);
    assert!(gitdir::missing_files(&gitdir).is_empty());
    assert_eq!(
        std::fs::read_to_string(gitdir.join(gitdir::HEAD_REF)).unwrap(),
        format!("{}\n", fixture.commit)
    );
    assert_eq!(
        std::fs::read_to_string(upper.join(".git")).unwrap(),
        format!("gitdir: {}\n", gitdir.display())
    );
    let index = std::fs::read(gitdir::index_path(&gitdir)).unwrap();
    let parsed = Index::parse(&index).unwrap();
    assert_eq!(parsed.entry_count(), 5);
    let fsmonitor = parsed.fsmonitor().unwrap();
    assert!(fsmonitor.all_valid());
    assert_eq!(Token::parse(fsmonitor.token), Ok(Token::creation(id)));
    parsed.check_cache_tree().unwrap();

    // The mount, the symlink, the counters, the event.
    assert_eq!(
        fixture.mounter.mounted(&fixture.slot_path(0)).unwrap().unwrap().upper,
        Some(upper.clone())
    );
    assert_eq!(std::fs::read_link(&link).unwrap(), fixture.slot_path(0));
    assert_eq!(fixture.counters.get(Counter::CreateCount), 1);
    assert_eq!(fixture.counters.get(Counter::CreateTemplateMisses), 1);
    assert_eq!(fixture.counters.get(Counter::CreateIndexBytes), index.len() as u64);
    let events = fixture.events.events();
    let made = events.iter().find(|event| event.op == event::op::WORKTREE_CREATE).unwrap();
    assert_eq!(made.worktree.as_deref(), Some(id.to_string().as_str()));
    assert_eq!(made.steps, created.steps);

    // Every git call of the creation had the hook off.
    for call in &fixture.git.calls()[git_calls_at_load..] {
        assert!(call.windows(2).any(|pair| pair == NO_HOOK), "{call:?}");
    }

    // Found by id, name, slot path, a path below it, and the symlink.
    for reference in [
        WorktreeRef::Id(id),
        WorktreeRef::Name("first".into()),
        WorktreeRef::Path(fixture.slot_path(0)),
        WorktreeRef::Path(fixture.slot_path(0).join("a/x.txt")),
        WorktreeRef::Path(link.clone()),
    ] {
        assert_eq!(lifecycle.find(&reference).unwrap().id, id, "{reference:?}");
    }
    assert_eq!(code(lifecycle.find(&WorktreeRef::Name("other".into()))), "worktree.unknown");

    // A second one takes the next slot; a name is taken once.
    let second = lifecycle.create(&fixture.spec()).unwrap().record;
    assert_eq!(second.slot, Slot::new(1));
    assert_eq!(second.name, second.id.to_string());
    assert!(second.id > id);
    assert_eq!(code(lifecycle.create(&fixture.named("first"))), "worktree.name_taken");
    assert_eq!(code(lifecycle.create(&fixture.named("a/b"))), "worktree.bad_name");
    assert_eq!(lifecycle.list().unwrap().len(), 2);
}

#[test]
fn a_failure_at_any_step_of_create_removes_what_was_made() {
    let fixture = Fixture::new("rollback");
    let lifecycle = fixture.lifecycle();
    lifecycle.load().unwrap();
    let link = fixture.dir.join("link");
    let spec = CreateSpec {
        link: Some(link.clone()),
        branch: Some("topic".into()),
        ..fixture.named("wanted")
    };
    let nothing_left = |what: &str| {
        assert_eq!(std::fs::read_dir(fixture.volume().worktrees()).unwrap().count(), 0, "{what}");
        let gitdirs = fixture.volume().common_dir().join("worktrees");
        assert!(std::fs::read_dir(gitdirs).map_or(true, |entries| entries.count() == 0), "{what}");
        assert!(!fixture.mounted(0), "{what}");
        assert!(link.symlink_metadata().is_err(), "{what}");
        assert!(lifecycle.list().unwrap().is_empty(), "{what}");
    };

    for (round, point) in CREATE_POINTS.into_iter().enumerate() {
        let failed = fail(&lifecycle, point, |lifecycle| lifecycle.create(&spec));
        assert_eq!(code(failed), "worktree.io", "{point}");
        nothing_left(point);
        // The branch stock git created is deleted again, only at the
        // commit creation put it at.
        let delete = format!("update-ref -d refs/heads/topic {}", fixture.commit);
        assert_eq!(fixture.git.called(&delete), round + 1, "{point}");
        assert_eq!(fixture.counters.get(Counter::CreateFailed), round as u64 + 1);
    }
    // The kernel refuses the mount.
    fixture.mounter.fail_next("mount");
    assert_eq!(code(lifecycle.create(&spec)), "worktree.mount");
    nothing_left("mount");
    // The symlink cannot be made: its directory is gone at step 6.
    let lost = CreateSpec { link: Some(fixture.dir.join("no/such/dir/link")), ..fixture.spec() };
    assert_eq!(code(lifecycle.create(&lost)), "worktree.io");
    nothing_left("link");
    // The snapshot is not visible: nothing is even started.
    let lower = fixture.config.run_layout().snapshot(&spec.snapshot);
    fixture.mounter.kill_lower(&lower);
    assert_eq!(code(lifecycle.create(&spec)), "worktree.snapshot_absent");
    fixture.mounter.revive_lower(&lower);

    // Name, slot and branch are free again.
    let created = lifecycle.create(&spec).unwrap().record;
    assert_eq!((created.slot, created.name.as_str()), (Slot::new(0), "wanted"));
    let events = fixture.events.events();
    let failed = events.iter().filter(|event| event.error.is_some()).count();
    assert_eq!(failed, CREATE_POINTS.len() + 3);
}

#[test]
fn a_crash_at_any_step_of_create_is_settled_by_attach_through_the_upper() {
    for point in CREATE_POINTS {
        // The worktree was never handed out: what create made goes.
        let fixture = Fixture::new("crash-create");
        let lifecycle = fixture.lifecycle();
        lifecycle.load().unwrap();
        crash(&lifecycle, point, |lifecycle| lifecycle.create(&fixture.named("lost")));
        let lifecycle = fixture.lifecycle();
        let loaded = lifecycle.load().unwrap();
        assert_eq!(loaded.records.len(), 1, "{point}");
        let id = loaded.records[0].id;
        let outcomes = lifecycle.attach(None).unwrap();
        if point == "create.live" {
            // The record says live and the overlay is there.
            assert!(
                matches!(&outcomes[..], [Attached::AlreadyMounted(_)]),
                "{point}: {outcomes:?}"
            );
            assert!(fixture.mounted(0));
            continue;
        }
        assert_eq!(loaded.records[0].state, WorktreeState::Creating, "{point}");
        assert!(
            matches!(&outcomes[..], [Attached::Refused(_, why)] if why.starts_with(CREATION_UNDONE)),
            "{point}: {outcomes:?}"
        );
        fixture.assert_gone(id);
        assert!(!fixture.mounted(0), "{point}");
        // The slot and the name are free.
        let next = lifecycle.create(&fixture.named("lost")).unwrap().record;
        assert_eq!(next.slot, Slot::new(0), "{point}");
    }

    for point in CREATE_POINTS {
        // The worktree was handed out and a power loss took the last
        // writes: its upper holds work, so it is kept and repaired.
        let fixture = Fixture::new("crash-create-work");
        let lifecycle = fixture.lifecycle();
        lifecycle.load().unwrap();
        crash(&lifecycle, point, |lifecycle| lifecycle.create(&fixture.spec()));
        fixture.mounter.reboot();
        let lifecycle = fixture.lifecycle();
        let id = lifecycle.load().unwrap().records[0].id;
        fixture.write_work(id, "a/new.txt");
        let outcomes = lifecycle.attach(None).unwrap();
        assert!(matches!(&outcomes[..], [Attached::Mounted(_)]), "{point}: {outcomes:?}");
        let record = fixture.record_on_disk(id).unwrap();
        assert_eq!(record.state, WorktreeState::Live, "{point}");
        assert!(fixture.mounted(0), "{point}");
        let gitdir = fixture.volume().gitdir(id);
        assert!(gitdir::missing_files(&gitdir).is_empty(), "{point}");
        assert!(fixture.volume().upper(id).join("a/new.txt").is_file(), "{point}");
        let index = std::fs::read(gitdir::index_path(&gitdir)).unwrap();
        let token = Token::parse(Index::parse(&index).unwrap().fsmonitor().unwrap().token).unwrap();
        // An index creation delivered stays; one attach had to rebuild
        // carries a token that is never current.
        let rebuilt = matches!(point, "create.upper" | "create.gitdir" | "create.mount");
        assert_eq!(token, if rebuilt { Token::never_current(id) } else { Token::creation(id) });
    }
}

#[test]
fn a_directory_without_a_readable_record_is_settled_by_its_upper() {
    let fixture = Fixture::new("unreadable");
    let lifecycle = fixture.lifecycle();
    lifecycle.load().unwrap();
    let empty = lifecycle.create(&fixture.spec()).unwrap().record.id;
    let full = lifecycle.create(&fixture.spec()).unwrap().record.id;
    fixture.write_work(full, "b/c/edited");
    for id in [empty, full] {
        // A power loss left the record short.
        let path = fixture.volume().record(id);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..40]).unwrap();
    }
    fixture.mounter.reboot();

    let lifecycle = fixture.lifecycle();
    let loaded = lifecycle.load().unwrap();
    assert!(loaded.records.is_empty());
    assert_eq!(loaded.unreadable.len(), 2);
    let failures = doctor::run(&lifecycle).unwrap();
    assert!(failures.iter().any(|finding| {
        finding.check == doctor::check::RECORDS && finding.severity == Severity::Failure
    }));
    let outcomes = lifecycle.attach(None).unwrap();
    assert_eq!(outcomes.len(), 2);
    for outcome in outcomes {
        let Attached::Refused(id, why) = outcome else { panic!("{outcome:?}") };
        if id == empty {
            assert!(why.starts_with(CREATION_UNDONE), "{why}");
            fixture.assert_gone(id);
        } else {
            assert!(why.starts_with(RECORD_UNREADABLE), "{why}");
            assert!(fixture.volume().upper(id).join("b/c/edited").is_file());
            assert!(fixture.volume().gitdir(id).is_dir());
        }
    }
    // The way out that needs no record.
    let dest = fixture.dir.join("salvaged");
    assert_eq!(salvage(&fixture.volume(), full, &dest).unwrap(), 1);
    assert_eq!(std::fs::read(dest.join("b/c/edited")).unwrap(), b"work");
}

#[test]
fn remove_refuses_on_work_on_an_unpushed_head_and_on_a_busy_mount() {
    let fixture = Fixture::new("refuse");
    let lifecycle = fixture.lifecycle();
    let id = lifecycle.create(&fixture.named("kept")).unwrap().record.id;
    let live = fixture.record_on_disk(id).unwrap();
    let still_live = |what: &str| {
        assert_eq!(fixture.record_on_disk(id).as_ref(), Some(&live), "{what}");
        assert!(fixture.mounted(0) && !fixture.hold_mounted(id), "{what}");
    };

    fixture.git.on("status --porcelain=v2", 0, "? new.txt\n", "");
    let refused = lifecycle.remove(id, false).unwrap_err();
    assert_eq!(refused.code(), "worktree.work_exists");
    assert!(refused.to_string().contains("? new.txt"), "{refused}");
    still_live("untracked file");

    // Stock git exits 0 after an lstat error: stderr alone refuses.
    fixture.git.on("status --porcelain=v2", 0, "", "error: cannot stat 'a/x.txt'\n");
    assert_eq!(code(lifecycle.remove(id, false)), "worktree.work_exists");
    still_live("stderr");
    fixture.git.on("status --porcelain=v2", 128, "", "");
    assert_eq!(code(lifecycle.remove(id, false)), "worktree.work_exists");
    still_live("exit code");

    fixture.git.on("status --porcelain=v2", 0, "", "");
    fixture.git.on("rev-list -n 1 HEAD --not --remotes=origin", 0, "abc\n", "");
    let unpushed = lifecycle.remove(id, false).unwrap_err();
    assert_eq!(unpushed.code(), "worktree.work_exists");
    still_live("unpushed");

    fixture.git.on("rev-list -n 1 HEAD --not --remotes=origin", 0, "", "");
    fixture.mounter.set_busy(&fixture.slot_path(0), true);
    assert_eq!(code(lifecycle.remove(id, false)), "worktree.busy");
    still_live("busy");
    assert_eq!(fixture.counters.get(Counter::RemoveRefused), 5);
    assert_eq!(fixture.counters.get(Counter::RemoveCount), 0);

    // Another operation holds the claim.
    let (claim, _) = lifecycle.claim(id, "fork").unwrap();
    assert_eq!(code(lifecycle.remove(id, true)), "worktree.claimed");
    drop(claim);

    // Forced and busy: detached lazily, condemned, never reaped.
    let removal = lifecycle.remove(id, true).unwrap();
    assert!(removal.condemned && removal.reap.is_none());
    let condemned = fixture.record_on_disk(id).unwrap();
    assert_eq!((condemned.state, condemned.slot), (WorktreeState::Condemned, None));
    assert!(!fixture.mounted(0) && !fixture.hold_mounted(id));
    assert!(fixture.mounter.calls().iter().any(|call| call.starts_with("detach ")));
    assert_eq!(fixture.counters.get(Counter::RemoveCondemned), 1);
    assert!(fixture.volume().upper(id).is_dir());
    // Its upper is not deleted while the process inside keeps the
    // detached overlay alive, by this agent or the next.
    assert_eq!(lifecycle.delete_condemned().unwrap(), 0);
    assert!(lifecycle.attach(None).unwrap().is_empty());
    assert_eq!(code(lifecycle.attach(Some(id))), "worktree.wrong_state");
    let again = fixture.lifecycle();
    again.load().unwrap();
    assert_eq!(again.delete_condemned().unwrap(), 0);
    assert!(fixture.volume().upper(id).is_dir());
    // The process leaves: the kernel lets go of the upper, and so does
    // the next call.
    fixture.mounter.set_upper_in_use(&fixture.volume().upper(id), false);
    assert_eq!(again.delete_condemned().unwrap(), 1);
    fixture.assert_gone(id);
    assert!(again.list().unwrap().is_empty());
}

#[test]
fn a_removal_is_answered_after_the_unmount_and_reaped_after_the_synced_record() {
    let fixture = Fixture::new("remove");
    let lifecycle = fixture.lifecycle();
    let link = fixture.dir.join("link");
    let spec = CreateSpec { link: Some(link.clone()), ..fixture.named("done") };
    let id = lifecycle.create(&spec).unwrap().record.id;
    let calls_before = fixture.git.calls().len();

    let removal = lifecycle.remove(id, false).unwrap();
    assert!(!removal.condemned);
    assert_eq!(removal.record.state, WorktreeState::Live);
    let names: Vec<&str> = removal.steps.iter().map(|step| step.name.as_str()).collect();
    assert_eq!(names, ["guard", "record", "hold", "unmount"]);
    // Answered: the slot and the name are free, the overlay lives on in
    // the hold, nothing is deleted.
    let removing = fixture.record_on_disk(id).unwrap();
    assert_eq!(removing.state, WorktreeState::Removing);
    assert!(removing.guard_stamp.is_some() && !removing.forced && !removing.deleting);
    assert!(!fixture.mounted(0) && fixture.hold_mounted(id));
    assert!(fixture.volume().upper(id).is_dir());
    assert!(link.symlink_metadata().is_err());
    // The branch is not: the reap can still keep the worktree, and a
    // kept worktree is the only one on its branch. Git's own state of
    // it stays where git put it until the reap deletes it (step 8).
    assert!(fixture.volume().gitdir(id).is_dir(), "the gitdir moved before the reap");
    let next = lifecycle.create(&fixture.named("done")).unwrap().record;
    assert_eq!(next.slot, Slot::new(0));
    // The guard ran stock git twice, hook off, untracked cache off.
    let guard = &fixture.git.calls()[calls_before..calls_before + 2];
    assert!(
        guard[0].join(" ").contains("-c core.fsmonitor=false -c core.untrackedCache=false status")
    );
    assert!(guard[1].join(" ").contains("-c core.fsmonitor=false rev-list"));
    // The order the kernel saw.
    let calls = fixture.mounter.calls();
    let position = |call: &str| calls.iter().position(|seen| seen.starts_with(call)).unwrap();
    let slot = fixture.slot_path(0);
    assert!(position("hold ") < position(&format!("unmount {}", slot.display())));

    // Attach never mounts it, and a second removal is refused.
    assert_eq!(code(lifecycle.attach(Some(id))), "worktree.wrong_state");
    assert_eq!(code(lifecycle.remove(id, true)), "worktree.wrong_state");

    // The reaper stops after the record that says the deletion began:
    // that record is on disk and the upper is whole.
    let job = removal.reap.unwrap();
    crash(&lifecycle, "reap.deleting", |lifecycle| lifecycle.reap(&job));
    let deleting = fixture.record_on_disk(id).unwrap();
    assert!(deleting.deleting && deleting.state == WorktreeState::Removing);
    assert!(fixture.volume().upper(id).join("a").is_dir());
    assert!(!fixture.hold_mounted(id));

    let lifecycle = fixture.lifecycle();
    let loaded = lifecycle.load().unwrap();
    assert_eq!(loaded.reaps, [job]);
    assert_eq!(lifecycle.reap(&job).unwrap(), Reaped::Deleted);
    fixture.assert_gone(id);
    // Idempotent.
    assert_eq!(lifecycle.reap(&job).unwrap(), Reaped::Deleted);
    assert_eq!(lifecycle.list().unwrap().len(), 1);
    assert_eq!(fixture.counters.get(Counter::RemoveCount), 1);
}

#[test]
fn work_that_arrives_after_the_guard_parks_the_worktree() {
    let fixture = Fixture::new("park");
    let lifecycle = fixture.lifecycle();
    let first = lifecycle.create(&fixture.named("late")).unwrap().record;
    let id = first.id;
    let removal = lifecycle.remove(id, false).unwrap();
    // A writer that was inside before the unmount and left: its file is
    // in the upper, changed after the guard's stamp.
    fixture.write_work(id, "b/late.txt");
    // The slot went to another worktree meanwhile.
    let other = lifecycle.create(&fixture.spec()).unwrap().record;
    assert_eq!(other.slot, Slot::new(0));

    // Answered, and git's state of the worktree is where it was: the
    // reap is about to keep it.
    assert!(fixture.volume().gitdir(id).is_dir());
    assert_eq!(lifecycle.reap(&removal.reap.unwrap()).unwrap(), Reaped::Parked);
    let parked = fixture.record_on_disk(id).unwrap();
    assert_eq!(
        (parked.state, parked.slot, parked.guard_stamp),
        (WorktreeState::Parked, None, None)
    );
    // A worktree that is kept has its gitdir, and so its branch.
    assert!(fixture.volume().gitdir(id).is_dir());
    assert!(!fixture.hold_mounted(id));
    assert_eq!(std::fs::read(fixture.volume().upper(id).join("b/late.txt")).unwrap(), b"work");
    assert_eq!(fixture.counters.get(Counter::RemoveParked), 1);
    // Listed, found by its name while no live worktree has it, never
    // mounted by a plain attach.
    assert_eq!(lifecycle.find(&WorktreeRef::Name("late".into())).unwrap().id, id);
    assert!(lifecycle.attach(None).unwrap().iter().all(|outcome| {
        matches!(outcome, Attached::AlreadyMounted(record) if record.id == other.id)
    }));
    let parked_finding = doctor::run(&lifecycle).unwrap();
    assert!(parked_finding.iter().any(|finding| {
        finding.check == doctor::check::PARKED && finding.severity == Severity::Warning
    }));
    // Without force a parked worktree is not removed: stock git cannot
    // look at it.
    assert_eq!(code(lifecycle.remove(id, false)), "worktree.wrong_state");

    // Not while an overlay of it is alive out of sight: two overlays
    // over one upper are undefined behaviour.
    fixture.mounter.set_upper_in_use(&fixture.volume().upper(id), true);
    let outcomes = lifecycle.attach(Some(id)).unwrap();
    assert!(
        matches!(&outcomes[..], [Attached::Refused(_, why)] if why.starts_with("worktree.overlay_alive")),
        "{outcomes:?}"
    );
    assert!(!fixture.mounted(1));
    fixture.mounter.set_upper_in_use(&fixture.volume().upper(id), false);

    // By id it comes back, at the lowest free slot, with its gitdir
    // pointing there.
    let outcomes = lifecycle.attach(Some(id)).unwrap();
    let [Attached::Mounted(back)] = &outcomes[..] else { panic!("{outcomes:?}") };
    assert_eq!((back.state, back.slot), (WorktreeState::Live, Slot::new(1)));
    assert!(fixture.mounted(1));
    assert_eq!(
        std::fs::read_to_string(fixture.volume().gitdir(id).join("gitdir")).unwrap(),
        format!("{}/.git\n", fixture.slot_path(1).display())
    );
    // Its upper was unmounted in between: the origin attributes of what
    // changed since the last attach were stripped.
    assert!(fixture.mounter.calls().iter().any(|call| call.starts_with("strip_origin_since ")));

    // A crash between its mount and its record: the record already says
    // where it went, and the next agent finds it there.
    fixture.mounter.unmount(&fixture.slot_path(1)).unwrap();
    let mut again = fixture.record_on_disk(id).unwrap();
    again.state = WorktreeState::Parked;
    again.slot = None;
    lifecycle.write_record(&again, Durability::None).unwrap();
    lifecycle.state().slots.release(Slot::new(1).unwrap(), id);
    crash(&lifecycle, "attach.mount", |lifecycle| lifecycle.attach(Some(id)));
    let lifecycle = fixture.lifecycle();
    let loaded = lifecycle.load().unwrap();
    let found = loaded.records.iter().find(|record| record.id == id).unwrap();
    assert_eq!((found.state, found.slot), (WorktreeState::Live, Slot::new(1)));
    assert!(fixture.mounted(1));
    assert_eq!(lifecycle.create(&fixture.spec()).unwrap().record.slot, Slot::new(2));
    // A mount the kernel refuses leaves it parked, without a slot.
    let third = lifecycle.create(&fixture.named("third")).unwrap().record.id;
    let job = lifecycle.remove(third, false).unwrap().reap.unwrap();
    fixture.write_work(third, "a/late");
    assert_eq!(lifecycle.reap(&job).unwrap(), Reaped::Parked);
    fixture.mounter.fail_next("mount");
    let refused = lifecycle.attach(Some(third)).unwrap();
    assert!(
        matches!(&refused[..], [Attached::Refused(_, why)] if why.starts_with("worktree.mount"))
    );
    let kept = fixture.record_on_disk(third).unwrap();
    assert_eq!((kept.state, kept.slot), (WorktreeState::Parked, None));
    assert_eq!(lifecycle.create(&fixture.spec()).unwrap().record.slot, Slot::new(3));

    // With force a parked worktree goes without a guard.
    let removal = lifecycle.remove(id, true).unwrap();
    assert_eq!(lifecycle.reap(&removal.reap.unwrap()).unwrap(), Reaped::Deleted);
    fixture.assert_gone(id);
}

/// One row of the resume table: where the removal stopped, what the
/// kernel lost, and what the reap of the next agent does.
#[test]
fn a_crash_at_any_step_of_remove_and_reap_resumes_by_what_is_found() {
    struct Row {
        /// Crash in `remove` here, or `None` to let it finish.
        remove_at: Option<&'static str>,
        /// Then crash in `reap` here.
        reap_at: Option<&'static str>,
        forced: bool,
        /// A reboot between the crash and the next agent.
        reboot: bool,
        expect: Reaped,
    }
    let row = |remove_at, reap_at, forced, reboot, expect| Row {
        remove_at,
        reap_at,
        forced,
        reboot,
        expect,
    };
    let rows = [
        // The removal was never answered: rolled back.
        row(Some("remove.record"), None, false, false, Reaped::RolledBack),
        row(Some("remove.hold"), None, false, false, Reaped::RolledBack),
        row(Some("remove.record"), None, true, false, Reaped::RolledBack),
        // Answered or about to be, the hold still mounted: finished.
        row(Some("remove.unmount"), None, false, false, Reaped::Deleted),
        row(None, None, false, false, Reaped::Deleted),
        row(None, None, true, false, Reaped::Deleted),
        // The hold was lost before the deletion began.
        row(Some("remove.unmount"), None, false, true, Reaped::Parked),
        row(None, None, false, true, Reaped::Parked),
        row(Some("remove.record"), None, false, true, Reaped::Parked),
        row(None, Some("reap.walk"), false, true, Reaped::Parked),
        // The reaper let go of the hold and stopped before the record.
        row(None, Some("reap.hold"), false, false, Reaped::Parked),
        // Forced: nothing to prove, the deletion goes on.
        row(None, None, true, true, Reaped::Deleted),
        row(None, Some("reap.hold"), true, false, Reaped::Deleted),
        row(Some("remove.record"), None, true, true, Reaped::Deleted),
        // The deletion had begun: it is finished, whatever is left.
        row(None, Some("reap.deleting"), false, false, Reaped::Deleted),
        row(None, Some("reap.deleting"), false, true, Reaped::Deleted),
        row(None, Some("reap.upper"), false, false, Reaped::Deleted),
        row(None, Some("reap.gitdir"), true, true, Reaped::Deleted),
    ];
    for (number, row) in rows.iter().enumerate() {
        let what = format!(
            "row {number}: remove at {:?}, reap at {:?}, forced {}, reboot {}",
            row.remove_at, row.reap_at, row.forced, row.reboot
        );
        let fixture = Fixture::new("resume");
        let lifecycle = fixture.lifecycle();
        let id = lifecycle.create(&fixture.named("target")).unwrap().record.id;
        fixture.write_work(id, "a/committed-and-pushed");
        // The work above is older than the guard: time passes.
        fixture.work_is_past(id);
        match row.remove_at {
            Some(point) => crash(&lifecycle, point, |lifecycle| lifecycle.remove(id, row.forced)),
            None => {
                let job = lifecycle.remove(id, row.forced).unwrap().reap.unwrap();
                if let Some(point) = row.reap_at {
                    crash(&lifecycle, point, |lifecycle| lifecycle.reap(&job));
                }
            }
        }
        if row.reboot {
            fixture.mounter.reboot();
            fixture.clock.reboot();
        }

        // The next agent: load, reap, attach.
        let lifecycle = fixture.lifecycle();
        let loaded = lifecycle.load().unwrap();
        assert_eq!(loaded.reaps, [ReapJob { id }], "{what}");
        assert_eq!(lifecycle.reap(&loaded.reaps[0]).unwrap(), row.expect, "{what}");
        assert!(!fixture.hold_mounted(id), "{what}");
        let attached = lifecycle.attach(None).unwrap();
        match row.expect {
            Reaped::RolledBack => {
                let record = fixture.record_on_disk(id).unwrap();
                assert_eq!(record.state, WorktreeState::Live, "{what}");
                assert_eq!((record.guard_stamp, record.forced), (None, false), "{what}");
                assert!(fixture.mounted(0), "{what}");
                assert!(fixture.volume().gitdir(id).is_dir(), "{what}");
                assert!(
                    matches!(&attached[..], [Attached::AlreadyMounted(_)]),
                    "{what}: {attached:?}"
                );
                // The slot is its own again.
                assert_eq!(
                    lifecycle.create(&fixture.spec()).unwrap().record.slot,
                    Slot::new(1),
                    "{what}"
                );
            }
            Reaped::Parked => {
                let record = fixture.record_on_disk(id).unwrap();
                assert_eq!((record.state, record.slot), (WorktreeState::Parked, None), "{what}");
                assert!(
                    fixture.volume().upper(id).join("a/committed-and-pushed").is_file(),
                    "{what}"
                );
                assert!(attached.is_empty() && !fixture.mounted(0), "{what}");
                // Kept: git sees it, with its branch.
                assert!(fixture.volume().gitdir(id).is_dir(), "{what}");
            }
            Reaped::Deleted => {
                fixture.assert_gone(id);
                assert!(attached.is_empty() && !fixture.mounted(0), "{what}");
                assert!(lifecycle.list().unwrap().is_empty(), "{what}");
            }
            Reaped::Condemned => panic!("no row of the table condemns"),
        }
    }
}

#[test]
fn a_slot_named_twice_goes_to_the_record_that_is_not_under_removal() {
    let fixture = Fixture::new("slots");
    let lifecycle = fixture.lifecycle();
    let removed = lifecycle.create(&fixture.named("old")).unwrap().record.id;
    let job = lifecycle.remove(removed, false).unwrap().reap.unwrap();
    let live = lifecycle.create(&fixture.named("new")).unwrap().record;
    assert_eq!(live.slot, Slot::new(0));
    assert_eq!(fixture.record_on_disk(removed).unwrap().slot, Slot::new(0));

    // The agent restarts with both records naming slot 0.
    let lifecycle = fixture.lifecycle();
    let loaded = lifecycle.load().unwrap();
    assert_eq!(loaded.reaps, [job]);
    assert!(lifecycle.slot_conflicts().is_empty());
    assert_eq!(lifecycle.create(&fixture.spec()).unwrap().record.slot, Slot::new(1));
    assert_eq!(lifecycle.reap(&job).unwrap(), Reaped::Deleted);
    assert!(fixture.mounted(0));

    // Two records that are not under removal and name one slot: damage.
    // Both are kept, neither is attached, and doctor says so.
    let mut twin = fixture.record_on_disk(live.id).unwrap();
    twin.id = WorktreeId::from_bytes([7; 16]);
    twin.name = "twin".into();
    std::fs::create_dir_all(fixture.volume().upper(twin.id)).unwrap();
    std::fs::write(fixture.volume().record(twin.id), twin.encode()).unwrap();
    fixture.mounter.reboot();
    let lifecycle = fixture.lifecycle();
    lifecycle.load().unwrap();
    let mut conflicts = lifecycle.slot_conflicts();
    conflicts.sort();
    let mut expected = vec![live.id, twin.id];
    expected.sort();
    assert_eq!(conflicts, expected);
    let outcomes = lifecycle.attach(None).unwrap();
    let refused = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, Attached::Refused(_, why) if why.starts_with(SLOT_CONFLICT)))
        .count();
    assert_eq!(refused, 2, "{outcomes:?}");
    assert!(!fixture.mounted(0));
    assert!(doctor::run(&lifecycle).unwrap().iter().any(|finding| {
        finding.check == doctor::check::SLOTS && finding.severity == Severity::Failure
    }));
}

#[test]
fn attach_mounts_what_is_safe_to_mount_and_says_why_not() {
    let fixture = Fixture::new("attach");
    let lifecycle = fixture.lifecycle();
    let record = lifecycle.create(&fixture.named("one")).unwrap().record;
    let id = record.id;
    let lower = fixture.config.run_layout().snapshot(&record.snapshot());
    let refused_with = |outcomes: &[Attached], code: &str| {
        assert!(
            matches!(outcomes, [Attached::Refused(_, why)] if why.starts_with(code)),
            "wanted {code}: {outcomes:?}"
        );
    };

    // The agent restarts: the overlay is there, over the same session.
    let lifecycle = fixture.lifecycle();
    assert!(matches!(&lifecycle.attach(None).unwrap()[..], [Attached::AlreadyMounted(_)]));

    // The session is lost and a new one is mounted at the same path:
    // the lower answers again, the old overlay does not.
    fixture.mounter.kill_lower(&lower);
    fixture.mounter.revive_lower(&lower);
    refused_with(&lifecycle.attach(None).unwrap(), "worktree.stale_overlay");
    assert!(doctor::run(&lifecycle).unwrap().iter().any(|finding| {
        finding.check == doctor::check::STALE_OVERLAYS && finding.severity == Severity::Failure
    }));
    // Its users are stopped and it is unmounted: now it mounts, and the
    // origin attributes since the last attach are stripped first.
    fixture.mounter.unmount(&fixture.slot_path(0)).unwrap();
    // The attach stamp is a change time of the volume's file system:
    // where its clock ticks coarsely (Linux before 6.13) an attach in
    // the tick of the creation would get the creation's stamp.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let outcomes = lifecycle.attach(None).unwrap();
    let [Attached::Mounted(mounted)] = &outcomes[..] else { panic!("{outcomes:?}") };
    assert_ne!(mounted.attach_stamp, record.attach_stamp);
    let calls = fixture.mounter.calls();
    let strip = calls.iter().rposition(|call| call.starts_with("strip_origin_since ")).unwrap();
    let mount = calls.iter().rposition(|call| call.starts_with("mount ")).unwrap();
    assert!(strip < mount);
    assert_eq!(fixture.counters.get(Counter::AttachCount), 1);

    // After a reboot: nothing is mounted. While the hold of an
    // unfinished removal is mounted, the upper is not mounted a second
    // time.
    fixture.mounter.hold(&fixture.slot_path(0), &fixture.config.run_layout().hold(id)).unwrap();
    fixture.mounter.unmount(&fixture.slot_path(0)).unwrap();
    refused_with(&lifecycle.attach(None).unwrap(), "worktree.hold_alive");
    fixture.mounter.reboot();

    // The snapshot is not visible.
    fixture.mounter.kill_lower(&lower);
    refused_with(&lifecycle.attach(None).unwrap(), "worktree.snapshot_absent");
    fixture.mounter.revive_lower(&lower);

    // The mirror does not hold the base, or a local branch is broken.
    fixture.git.on("rev-list --no-walk", 128, "", "fatal: bad object\n");
    refused_with(&lifecycle.attach(None).unwrap(), "worktree.history_absent");
    fixture.git.on("rev-list --no-walk", 0, "", "");
    fixture.git.on("for-each-ref", 128, "", "fatal: missing object for refs/heads/x\n");
    refused_with(&lifecycle.attach(None).unwrap(), "worktree.history_absent");
    fixture.git.on("for-each-ref", 0, "", "");
    assert!(!fixture.mounted(0));
    assert_eq!(fixture.counters.get(Counter::AttachRefused), 5);

    // The kernel refuses: the error is the outcome, the upper is whole.
    fixture.mounter.fail_next("mount");
    refused_with(&lifecycle.attach(None).unwrap(), "worktree.mount");

    assert!(matches!(&lifecycle.attach(None).unwrap()[..], [Attached::Mounted(_)]));
    assert!(fixture.mounted(0));
    // What stock git lists for a worktree with the pinned configuration.
    let mut listing: String =
        gitdir::PINNED_COMMON.iter().map(|(key, value)| format!("{key}\n{value}\0")).collect();
    listing.push_str(&format!("core.fsmonitor\n{}\0", fixture.config.hook_command(id)));
    let mirror = fixture.config.node_layout().mirror();
    listing.push_str(&format!("remote.origin.url\n{}\0", mirror.display()));
    listing.push_str(&format!("remote.origin.fetch\n{}\0", gitdir::REMOTE_FETCH));
    fixture.git.on("config --list -z", 0, &listing, "");
    let healthy = doctor::run(&lifecycle).unwrap();
    // The variables of the process that runs this test are not the
    // fixture's.
    assert!(
        healthy.iter().all(|finding| {
            finding.severity == Severity::Ok || finding.check == doctor::check::OUTSIDE_STATE
        }),
        "{healthy:#?}"
    );
    // A key that differs, one that is forbidden and one that is missing
    // are each a finding.
    let broken =
        listing.replace("index.skipHash\ntrue", "index.skipHash\nfalse") + "core.bare\nfalse\0";
    fixture.git.on("config --list -z", 0, &broken.replace("gc.auto\n0\0", ""), "");
    let differences: Vec<String> = doctor::run(&lifecycle)
        .unwrap()
        .into_iter()
        .filter(|finding| finding.check == doctor::check::CONFIG)
        .map(|finding| finding.message)
        .collect();
    assert_eq!(differences.len(), 3, "{differences:#?}");
    fixture.git.on("config --list -z", 0, &listing, "");
    let checks: std::collections::BTreeSet<&str> =
        healthy.iter().map(|finding| finding.check.as_str()).collect();
    assert_eq!(checks.len(), doctor::check::ALL.len());
}

#[test]
fn no_git_call_under_a_claim_runs_the_hook() {
    // The same flows over the scripted git of the agent's tests, whose
    // own check this is.
    let fixture = Fixture::new("no-hook");
    let git = Arc::new(ScriptedGit::new());
    let lifecycle = Lifecycle::new(Deps {
        config: fixture.config.clone(),
        mounter: fixture.mounter.clone(),
        git: git.clone(),
        trees: fixture.trees.clone(),
        clock: fixture.clock.clone(),
        counters: fixture.counters.clone(),
        events: fixture.events.clone(),
    });
    lifecycle.load().unwrap();
    // Making the common dir is not under a claim and loads no index.
    let before = git.calls_with_hook().len();
    let spec = CreateSpec { branch: Some("topic".into()), ..fixture.named("one") };
    let id = lifecycle.create(&spec).unwrap().record.id;
    lifecycle.attach(None).unwrap();
    doctor::run(&lifecycle).unwrap();
    lifecycle.detach().unwrap();
    lifecycle.attach(None).unwrap();
    let job = lifecycle.remove(id, false).unwrap().reap.unwrap();
    lifecycle.reap(&job).unwrap();
    assert!(git.calls().len() > before + 8);
    // The detach unloaded the volume, and the load after it made sure of
    // the common dir again: `git init` and `git config` there, which
    // load no index and run under no claim. Nothing else ran with the
    // hook on.
    for call in &git.calls_with_hook()[before..] {
        assert!(matches!(call[0].as_str(), "init" | "config"), "{call:?}");
    }
}

#[test]
fn the_creation_stamp_waits_a_tick_on_a_coarse_clock() {
    let slack = hr_track::judge::STAMP_SLACK_NS;
    let start = 1_700_000_000_003_500_000u64;
    let run = |tick: u64, sleeps: bool, work_ns: u64| {
        let fixture = Fixture::new("stamp");
        let stamps = Arc::new(TickStamps {
            clock: fixture.clock.clone(),
            tick,
            sleeps,
            work_ns,
            seen: Mutex::new(HashMap::new()),
        });
        let lifecycle = fixture.lifecycle().with_stamps(stamps);
        let record = lifecycle.create(&fixture.spec()).unwrap().record;
        (
            record.creation_stamp.ctime_ns(),
            fixture.counters.get(Counter::CreateStampWaits),
            record.state,
        )
    };
    // Fine-grained stamps and enough work between what creation wrote
    // and the stamp: no wait. The first touch is the one of step 2.
    let (stamp, waits, _) = run(1, true, 200_000);
    assert_eq!((stamp, waits), (start + 400_000, 0));
    // Fine-grained stamps that tie with what creation wrote: one wait
    // for what is missing, and the stamp leads by more than the slack.
    let (stamp, waits, _) = run(1, true, 0);
    assert_eq!((stamp, waits), (start + slack + 2, 1));
    // A 4 ms tick: the short wait stays inside it, the long one leaves
    // it.
    let tick = 4_000_000;
    let (stamp, waits, _) = run(tick, true, 0);
    assert_eq!((stamp, waits), ((start + slack + 2 + 10_000_000) / tick * tick, 2));
    assert!(stamp > start / tick * tick + slack);
    // A 10 ms tick, as a kernel with 100 ticks a second has.
    let tick = 10_000_000;
    let (stamp, waits, _) = run(tick, true, 0);
    assert_eq!((stamp, waits), (start / tick * tick + tick, 2));
    // A clock that does not move: after two waits the worktree is made
    // all the same, and its first answer will be `/`.
    let tick = 1_000_000_000;
    let (stamp, waits, state) = run(tick, false, 0);
    assert_eq!((stamp, waits, state), (start / tick * tick, 2, WorktreeState::Live));
}

/// Change times of a kernel that hands a touch an old time once: every
/// path has the change time `base`, the touch of step 2 and the first
/// touch of step 6 get `base` too, and every later touch gets the
/// clock, a millisecond on. A sleep is a failure.
#[derive(Debug)]
struct StaleOnce {
    base: u64,
    touches: std::sync::atomic::AtomicU32,
}

impl StampSource for StaleOnce {
    fn touch(&self, _cookie: &Path) -> std::io::Result<u64> {
        let earlier = self.touches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(if earlier < 2 { self.base } else { self.base + 1_000_000 })
    }

    fn ctime_ns(&self, _path: &Path) -> std::io::Result<u64> {
        Ok(self.base)
    }

    fn sleep(&self, ns: u64) {
        panic!("creation slept {ns} ns for a stamp the next touch had");
    }
}

#[test]
fn a_touch_that_gets_an_old_time_is_repeated_before_anything_sleeps() {
    let fixture = Fixture::new("stale-touch");
    let base = 1_700_000_000_000_000_000;
    let stamps = Arc::new(StaleOnce { base, touches: std::sync::atomic::AtomicU32::new(0) });
    let lifecycle = fixture.lifecycle().with_stamps(stamps.clone());
    let record = lifecycle.create(&fixture.spec()).unwrap().record;
    assert_eq!(record.creation_stamp.ctime_ns(), base + 1_000_000);
    assert_eq!(fixture.counters.get(Counter::CreateStampWaits), 0);
    // Step 2, the old time, the clock: three touches and no more.
    assert_eq!(stamps.touches.load(std::sync::atomic::Ordering::SeqCst), 3);
}

/// The change times of the file system, with a step of its clock put
/// between the upper root and the `.git` file. At creation's first
/// reading of a change time, which is the upper root's in step 6, this
/// waits until a touch gets a later time than the touch before it and
/// writes the `.git` file again with the content it has. The root
/// keeps its time and the file gets a later one, as when the step
/// falls between the making and the writing of the file in step 3.
#[derive(Debug)]
struct LateDotGit {
    /// A file beside the volume whose touches tell the time.
    probe: PathBuf,
    armed: std::sync::atomic::AtomicBool,
}

impl StampSource for LateDotGit {
    fn touch(&self, cookie: &Path) -> std::io::Result<u64> {
        FileStamps.touch(cookie)
    }

    fn ctime_ns(&self, path: &Path) -> std::io::Result<u64> {
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let dot_git = gitdir::dot_git_path(path);
            let content = std::fs::read(&dot_git)?;
            let before = FileStamps.touch(&self.probe)?;
            while FileStamps.touch(&self.probe)? == before {
                std::hint::spin_loop();
            }
            std::fs::write(&dot_git, content)?;
        }
        FileStamps.ctime_ns(path)
    }

    fn sleep(&self, ns: u64) {
        FileStamps.sleep(ns);
    }
}

#[test]
fn a_removal_right_after_a_creation_whose_git_file_is_its_latest_change_deletes() {
    let fixture = Fixture::new("late-dot-git");
    let stamps = Arc::new(LateDotGit {
        probe: fixture.dir.join("clock"),
        armed: std::sync::atomic::AtomicBool::new(true),
    });
    let lifecycle = fixture.lifecycle().with_stamps(stamps);
    let record = lifecycle.create(&fixture.named("one")).unwrap().record;
    let upper = fixture.volume().upper(record.id);
    let dot_git = FileStamps.ctime_ns(&gitdir::dot_git_path(&upper)).unwrap();
    // What was arranged: the file changed after the root.
    assert!(dot_git > FileStamps.ctime_ns(&upper).unwrap());

    // The guard's stamp is the next touch of the cookie. With a
    // creation stamp in the file's clock step it fell there too, and
    // the reap parked a worktree that held no work.
    let job = lifecycle.remove(record.id, false).unwrap().reap.unwrap();
    assert_eq!(lifecycle.reap(&job).unwrap(), Reaped::Deleted);
    fixture.assert_gone(record.id);
    assert!(record.creation_stamp.ctime_ns() > dot_git + hr_track::judge::STAMP_SLACK_NS);
}

/// The change times of the file system, with one entry of the upper
/// gone before step 6 reads its change time. At creation's first
/// reading of a change time, which is the upper root's in step 6, this
/// removes `gone` from the upper.
#[derive(Debug)]
struct GoneFromUpper {
    gone: &'static str,
    armed: std::sync::atomic::AtomicBool,
}

impl StampSource for GoneFromUpper {
    fn touch(&self, cookie: &Path) -> std::io::Result<u64> {
        FileStamps.touch(cookie)
    }

    fn ctime_ns(&self, path: &Path) -> std::io::Result<u64> {
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let gone = path.join(self.gone);
            if gone.is_dir() {
                std::fs::remove_dir(&gone)?;
            } else {
                std::fs::remove_file(&gone)?;
            }
        }
        FileStamps.ctime_ns(path)
    }

    fn sleep(&self, ns: u64) {
        FileStamps.sleep(ns);
    }
}

/// A creation with `gone` removed from its upper before step 6 reads
/// it: the creation fails with the error of that reading and is taken
/// back as after any failed step.
fn a_creation_with_this_gone_at_step_6_is_taken_back(name: &str, gone: &'static str) {
    let fixture = Fixture::new(name);
    let stamps = Arc::new(GoneFromUpper { gone, armed: std::sync::atomic::AtomicBool::new(true) });
    let lifecycle = fixture.lifecycle().with_stamps(stamps);
    let failed = lifecycle.create(&fixture.named("one")).unwrap_err();
    let WorktreeError::Io { op, path, source } = &failed else { panic!("{failed:?}") };
    assert_eq!((*op, source.kind()), ("stat", std::io::ErrorKind::NotFound), "{failed:?}");
    assert!(path.ends_with(&format!("/upper/{gone}")), "{path}");
    // Nothing is left: no record, no upper, no gitdir, no mount.
    assert_eq!(std::fs::read_dir(fixture.volume().worktrees()).unwrap().count(), 0);
    let gitdirs = fixture.volume().common_dir().join("worktrees");
    assert!(std::fs::read_dir(gitdirs).map_or(true, |entries| entries.count() == 0));
    assert!(!fixture.mounted(0) && lifecycle.list().unwrap().is_empty());
    assert_eq!(fixture.counters.get(Counter::CreateFailed), 1);
    // The name and the slot are free: the same creation with nothing
    // removed under it is answered.
    let created = lifecycle.create(&fixture.named("one")).unwrap().record;
    assert_eq!((created.state, created.slot), (WorktreeState::Live, Slot::new(0)));
}

#[test]
fn a_creation_whose_git_file_is_gone_at_step_6_fails_and_is_taken_back() {
    a_creation_with_this_gone_at_step_6_is_taken_back("gone-dot-git", ".git");
}

#[test]
fn a_creation_whose_top_level_directory_is_gone_at_step_6_fails_and_is_taken_back() {
    a_creation_with_this_gone_at_step_6_is_taken_back("gone-directory", "a");
}

#[test]
fn a_fork_copies_the_upper_under_a_token_that_is_never_current() {
    let fixture = Fixture::new("fork");
    let lifecycle = fixture.lifecycle();
    let source = lifecycle.create(&fixture.named("source")).unwrap().record;
    fixture.write_work(source.id, "a/edited.txt");
    fixture.write_work(source.id, "untracked/deep/file");
    let head = Oid::from_bytes([0xab; 20]);
    fixture.git.on("rev-parse --verify HEAD^{commit}", 0, &format!("{head}\n"), "");
    let source_gitdir = fixture.volume().gitdir(source.id);
    let source_index = std::fs::read(gitdir::index_path(&source_gitdir)).unwrap();
    let source_seen = std::fs::read(fixture.volume().seen(source.id)).unwrap();

    let forked = lifecycle.fork(source.id, None, Some("copy"), None).unwrap();
    let fork = &forked.record;
    assert_eq!(
        (fork.state, fork.slot, fork.name.as_str()),
        (WorktreeState::Live, Slot::new(1), "copy")
    );
    assert_eq!(
        (fork.base, fork.root_tree, fork.view),
        (source.base, source.root_tree, source.view)
    );
    assert_ne!(fork.creation_epoch, source.creation_epoch);
    // The upper is a copy, with its own `.git` file.
    let upper = fixture.volume().upper(fork.id);
    assert_eq!(std::fs::read(upper.join("a/edited.txt")).unwrap(), b"work");
    assert_eq!(std::fs::read(upper.join("untracked/deep/file")).unwrap(), b"work");
    let gitdir = fixture.volume().gitdir(fork.id);
    assert_eq!(
        std::fs::read_to_string(upper.join(".git")).unwrap(),
        format!("gitdir: {}\n", gitdir.display())
    );
    assert!(fixture.mounter.calls().iter().any(|call| call.starts_with("copy_upper ")));
    // HEAD is detached at the source's commit, not at the base.
    assert_eq!(
        std::fs::read_to_string(gitdir.join(gitdir::HEAD_REF)).unwrap(),
        format!("{head}\n")
    );
    // The index is the source's but for the token.
    let index = std::fs::read(gitdir::index_path(&gitdir)).unwrap();
    assert_eq!(index.len(), source_index.len());
    let token = Token::parse(Index::parse(&index).unwrap().fsmonitor().unwrap().token).unwrap();
    assert_eq!(token, Token::never_current(fork.id));
    let differing = index.iter().zip(&source_index).filter(|(a, b)| a != b).count();
    assert!(differing <= Token::LEN, "{differing} bytes differ");
    // The source is as it was.
    assert_eq!(std::fs::read(gitdir::index_path(&source_gitdir)).unwrap(), source_index);
    assert_eq!(std::fs::read(fixture.volume().seen(source.id)).unwrap(), source_seen);
    assert!(fixture.volume().seen(fork.id).is_file());
    assert_eq!(fixture.counters.get(Counter::ForkCount), 1);
    assert!(fixture.mounted(0) && fixture.mounted(1));

    // On a new branch, which stock git creates and must not find.
    let branched = lifecycle.fork(source.id, Some("fix"), None, None).unwrap().record;
    assert_eq!(
        std::fs::read_to_string(fixture.volume().gitdir(branched.id).join(gitdir::HEAD_REF))
            .unwrap(),
        "ref: refs/heads/fix\n"
    );
    assert_eq!(fixture.git.called(&format!("update-ref refs/heads/fix {head}")), 1);
    fixture.git.on("update-ref refs/heads/taken", 1, "", "fatal: reference already exists\n");
    assert_eq!(
        code(lifecycle.fork(source.id, Some("taken"), None, None)),
        "worktree.branch_in_use"
    );

    // A git operation in progress in the source refuses.
    std::fs::write(source_gitdir.join("MERGE_HEAD"), b"x").unwrap();
    assert_eq!(code(lifecycle.fork(source.id, None, None, None)), "worktree.operation_in_progress");
    std::fs::remove_file(source_gitdir.join("MERGE_HEAD")).unwrap();

    // The source's index changes while it is copied: the fork is taken
    // back whole.
    let before = lifecycle.list().unwrap().len();
    let moved = fail(&lifecycle, "create.index", |lifecycle| {
        lifecycle.fork(source.id, None, Some("torn"), None)
    });
    assert_eq!(code(moved), "worktree.io");
    assert_eq!(lifecycle.list().unwrap().len(), before);

    // Only a mounted, live worktree is forked.
    fixture.mounter.unmount(&fixture.slot_path(0)).unwrap();
    assert_eq!(code(lifecycle.fork(source.id, None, None, None)), "worktree.wrong_state");
}

/// A worktree is made for a process that must see it. One that took a
/// private copy of the mount table before the worktree was mounted sees
/// the bare slot directory there: the creation and the fork are taken
/// back whole, and a caller of which it cannot be told is treated the
/// same (R-ENG-FAIL-CLOSED, R-ENG-NO-WORK-LOST).
#[test]
fn a_worktree_its_caller_does_not_see_is_taken_back() {
    let fixture = Fixture::new("unseen");
    let lifecycle = fixture.lifecycle();
    lifecycle.load().unwrap();
    let link = fixture.dir.join("link");
    let spec = CreateSpec {
        link: Some(link.clone()),
        branch: Some("topic".into()),
        ..fixture.named("wanted")
    };
    let asked = |path: &Path| {
        let call = format!("seen_by {}", path.display());
        fixture.mounter.calls().iter().filter(|made| **made == call).count()
    };
    let called =
        |name: &str| fixture.mounter.calls().iter().filter(|call| call.starts_with(name)).count();
    let slot = fixture.slot_path(0);
    // A process with a private copy of the mount table, taken before
    // the worktree exists.
    let copied = 4242;
    fixture.mounter.take_private_copy(copied);

    let events = fixture.events.events().len();
    let refused = lifecycle.create_for(&spec, copied).unwrap_err();
    assert_eq!(
        (refused.code(), refused.kind()),
        ("worktree.unseen", hr_common::ErrorKind::Unsupported)
    );
    let text = refused.to_string();
    assert!(text.contains("pid 4242") && text.contains(&slot.display().to_string()), "{text}");
    // It was asked about the slot, once, after the overlay was mounted
    // there, and the overlay was unmounted again.
    assert_eq!((asked(&slot), called("mount "), called("unmount ")), (1, 1, 1));
    let calls = fixture.mounter.calls();
    let at = |name: &str| calls.iter().position(|call| call.starts_with(name)).unwrap();
    assert!(at("mount ") < at("seen_by ") && at("seen_by ") < at("unmount "), "{calls:?}");
    // Nothing is left: no record, no upper, no gitdir, no mount, no
    // symlink, and the branch stock git created is deleted again.
    assert_eq!(std::fs::read_dir(fixture.volume().worktrees()).unwrap().count(), 0);
    let gitdirs = fixture.volume().common_dir().join("worktrees");
    assert!(std::fs::read_dir(gitdirs).map_or(true, |entries| entries.count() == 0));
    assert!(!fixture.mounted(0) && link.symlink_metadata().is_err());
    assert!(lifecycle.list().unwrap().is_empty());
    let delete = format!("update-ref -d refs/heads/topic {}", fixture.commit);
    assert_eq!(fixture.git.called(&delete), 1);
    assert_eq!(fixture.counters.get(Counter::CreateFailed), 1);
    // One event, a failed creation that names the refusal.
    let all = fixture.events.events();
    assert_eq!(all.len(), events + 1);
    let last = all.last().unwrap();
    assert_eq!(
        (last.op.as_str(), last.outcome),
        (event::op::WORKTREE_CREATE, event::Outcome::Error)
    );
    assert_eq!(last.error.as_ref().unwrap().code, "worktree.unseen");

    // An answer that cannot be had takes the creation back too.
    fixture.mounter.fail_next("seen_by");
    assert_eq!(code(lifecycle.create_for(&spec, 11)), "worktree.mount");
    assert!(lifecycle.list().unwrap().is_empty() && !fixture.mounted(0));
    assert_eq!(std::fs::read_dir(fixture.volume().worktrees()).unwrap().count(), 0);

    // A caller that sees the node's mounts as they are made is served,
    // at the slot the two refusals gave back.
    let source = lifecycle.create_for(&fixture.named("source"), 11).unwrap().record;
    assert_eq!((source.state, source.slot), (WorktreeState::Live, Slot::new(0)));
    assert_eq!(asked(&slot), 3);
    // A creation for nobody asks nothing.
    let plain = lifecycle.create(&fixture.named("plain")).unwrap().record;
    assert_eq!(asked(&fixture.slot_path(1)), 0);

    // A fork: a copy of the mount table taken now has the source and
    // will not have the fork.
    let head = Oid::from_bytes([0xab; 20]);
    fixture.git.on("rev-parse --verify HEAD^{commit}", 0, &format!("{head}\n"), "");
    fixture.mounter.take_private_copy(copied);
    let source_index =
        std::fs::read(gitdir::index_path(&fixture.volume().gitdir(source.id))).unwrap();
    let records = lifecycle.list().unwrap().len();
    let forked = lifecycle.fork_for(source.id, Some("fix"), Some("copy"), None, copied);
    assert_eq!(code(forked), "worktree.unseen");
    assert_eq!(asked(&fixture.slot_path(2)), 1);
    assert_eq!(lifecycle.list().unwrap().len(), records);
    assert_eq!(std::fs::read_dir(fixture.volume().worktrees()).unwrap().count(), records);
    assert!(!fixture.mounted(2) && fixture.mounted(0) && fixture.mounted(1));
    assert_eq!(fixture.git.called(&format!("update-ref -d refs/heads/fix {head}")), 1);
    // The source is as it was.
    assert_eq!(
        std::fs::read(gitdir::index_path(&fixture.volume().gitdir(source.id))).unwrap(),
        source_index
    );
    // The same fork for a caller that sees it, and for nobody.
    let seen = lifecycle.fork_for(source.id, None, Some("copy"), None, 11).unwrap().record;
    assert_eq!((seen.slot, asked(&fixture.slot_path(2))), (Slot::new(2), 2));
    let unasked = lifecycle.fork(plain.id, None, None, None).unwrap().record;
    assert_eq!((unasked.slot, asked(&fixture.slot_path(3))), (Slot::new(3), 0));
}

#[test]
fn a_source_that_moves_under_a_fork_takes_the_fork_back() {
    /// A git whose HEAD moves after it was read once.
    #[derive(Debug, Default)]
    struct MovingHead(Mutex<u8>);
    impl GitRunner for MovingHead {
        fn run(&self, call: &GitCall<'_>) -> Result<GitOutput, GitError> {
            let mut stdout = Vec::new();
            if call.args.contains(&"HEAD^{commit}") {
                let mut reads = self.0.lock().unwrap();
                *reads += 1;
                stdout = format!("{}\n", Oid::from_bytes([*reads; 20])).into_bytes();
            }
            Ok(GitOutput { code: Some(0), stdout, stderr: Vec::new() })
        }
    }
    let fixture = Fixture::new("fork-moved");
    let lifecycle = Lifecycle::new(Deps {
        config: fixture.config.clone(),
        mounter: fixture.mounter.clone(),
        git: Arc::new(MovingHead::default()),
        trees: fixture.trees.clone(),
        clock: fixture.clock.clone(),
        counters: fixture.counters.clone(),
        events: fixture.events.clone(),
    });
    let source = lifecycle.create(&fixture.spec()).unwrap().record;
    let link = fixture.dir.join("fork-link");
    let refused = lifecycle.fork(source.id, Some("new"), Some("moved"), Some(&link));
    assert_eq!(code(refused), "worktree.operation_in_progress");
    // Nothing of the fork is left, and the source is untouched.
    assert_eq!(lifecycle.list().unwrap().len(), 1);
    assert_eq!(std::fs::read_dir(fixture.volume().worktrees()).unwrap().count(), 1);
    assert!(!fixture.mounted(1) && fixture.mounted(0));
    assert!(link.symlink_metadata().is_err());
    assert_eq!(lifecycle.create(&fixture.named("moved")).unwrap().record.slot, Slot::new(1));
}

#[test]
fn detach_unmounts_syncs_and_ends_the_attach_instance_only_when_nothing_stayed() {
    let fixture = Fixture::new("detach");
    let lifecycle = fixture.lifecycle();
    let attach = lifecycle.load().unwrap().attach;
    let busy = lifecycle.create(&fixture.spec()).unwrap().record.id;
    let free = lifecycle.create(&fixture.spec()).unwrap().record.id;
    fixture.mounter.set_busy(&fixture.slot_path(0), true);

    let detached = lifecycle.detach().unwrap();
    assert_eq!((detached.unmounted, detached.busy.as_slice()), (1, &[busy][..]));
    assert!(fixture.mounted(0) && !fixture.mounted(1));
    assert!(fixture.config.run_layout().attach_instance().is_file());
    assert!(!fixture.mounter.calls().iter().any(|call| call.starts_with("sync ")));
    assert_eq!(lifecycle.attach_instance(), attach);

    fixture.mounter.set_busy(&fixture.slot_path(0), false);
    let detached = lifecycle.detach().unwrap();
    assert_eq!((detached.unmounted, detached.busy.len()), (1, 0));
    assert!(!fixture.config.run_layout().attach_instance().exists());
    assert!(fixture.mounter.calls().iter().any(|call| call.starts_with("sync ")));
    // The records stay live.
    for id in [busy, free] {
        assert_eq!(fixture.record_on_disk(id).unwrap().state, WorktreeState::Live);
    }

    // The next operation loads the volume under a new attach instance,
    // which ends every epoch, and mounts both again.
    let outcomes = lifecycle.attach(None).unwrap();
    assert_eq!(
        outcomes.iter().filter(|outcome| matches!(outcome, Attached::Mounted(_))).count(),
        2
    );
    assert_ne!(lifecycle.attach_instance(), attach);
    // An agent restart keeps the instance.
    let again = fixture.lifecycle();
    let loaded = again.load().unwrap();
    assert!(!loaded.new_attach);
    assert_eq!(loaded.attach, lifecycle.attach_instance());

    // An unfinished removal's hold keeps the volume attached.
    let removal = lifecycle.remove(free, true).unwrap();
    let detached = lifecycle.detach().unwrap();
    assert_eq!(detached.busy, [free]);
    lifecycle.reap(&removal.reap.unwrap()).unwrap();
    assert!(lifecycle.detach().unwrap().busy.is_empty());
}

#[test]
fn the_symlink_and_the_branch_follow_their_rules() {
    let fixture = Fixture::new("link-branch");
    let lifecycle = fixture.lifecycle();
    lifecycle.load().unwrap();
    let link = fixture.dir.join("link");

    // A file at the symlink's path refuses before anything is made.
    std::fs::write(&link, b"mine").unwrap();
    let linked = CreateSpec { link: Some(link.clone()), ..fixture.spec() };
    assert_eq!(code(lifecycle.create(&linked)), "worktree.link_taken");
    assert_eq!(std::fs::read_dir(fixture.volume().worktrees()).unwrap().count(), 0);
    std::fs::remove_file(&link).unwrap();
    // So does a symlink to somewhere else.
    std::os::unix::fs::symlink("/somewhere/else", &link).unwrap();
    assert_eq!(code(lifecycle.create(&linked)), "worktree.link_taken");
    std::fs::remove_file(&link).unwrap();

    // A symlink into the slot root is replaced.
    let first = lifecycle.create(&linked).unwrap().record;
    let second = lifecycle.create(&linked).unwrap().record;
    assert_eq!(std::fs::read_link(&link).unwrap(), fixture.slot_path(1));
    // Removing the first leaves the symlink: it points at the second.
    lifecycle.remove(first.id, true).unwrap();
    assert_eq!(std::fs::read_link(&link).unwrap(), fixture.slot_path(1));
    lifecycle.remove(second.id, true).unwrap();
    assert!(link.symlink_metadata().is_err());

    // A branch another worktree has checked out.
    let branch = |name: &str| CreateSpec { branch: Some(name.to_owned()), ..fixture.spec() };
    fixture.git.on(
        "worktree list --porcelain",
        0,
        "worktree /x\nHEAD abc\nbranch refs/heads/busy\n\n",
        "",
    );
    let refused = lifecycle.create(&branch("busy")).unwrap_err();
    assert_eq!(refused.code(), "worktree.branch_in_use");
    assert!(refused.to_string().contains("checked out"), "{refused}");
    // A new branch is created by stock git with an empty old value.
    let created = lifecycle.create(&branch("new")).unwrap();
    assert_eq!(created.steps[0].name, step::BRANCH);
    let zero = "0".repeat(40);
    assert_eq!(
        fixture.git.called(&format!("update-ref refs/heads/new {} {zero}", fixture.commit)),
        1
    );
    let head = fixture.volume().gitdir(created.record.id).join(gitdir::HEAD_REF);
    assert_eq!(std::fs::read_to_string(head).unwrap(), "ref: refs/heads/new\n");
    // An existing branch is used only at the base.
    fixture.git.on("update-ref refs/heads/old", 1, "", "fatal: reference already exists\n");
    fixture.git.on(
        "rev-parse --verify --quiet refs/heads/old",
        0,
        &format!("{}\n", fixture.commit),
        "",
    );
    lifecycle.create(&branch("old")).unwrap();
    fixture.git.on("update-ref refs/heads/moved", 1, "", "fatal: reference already exists\n");
    fixture.git.on("rev-parse --verify --quiet refs/heads/moved", 0, &format!("{}\n", blob(9)), "");
    let moved = lifecycle.create(&branch("moved")).unwrap_err();
    assert!(moved.to_string().contains("not at the base"), "{moved}");
    // Not a branch name.
    fixture.git.on("check-ref-format refs/heads/bad..name", 1, "", "");
    assert_eq!(code(lifecycle.create(&branch("bad..name"))), "worktree.branch_in_use");
}

#[test]
fn every_slot_in_use_is_said_so() {
    let fixture = Fixture::new("no-slot");
    let lifecycle = fixture.lifecycle();
    lifecycle.load().unwrap();
    {
        let mut state = lifecycle.state();
        while state.slots.claim(WorktreeId::from_bytes([9; 16])).is_some() {}
    }
    let full = lifecycle.create(&fixture.spec()).unwrap_err();
    assert_eq!(full.code(), "worktree.no_slot");
    assert_eq!(std::fs::read_dir(fixture.volume().worktrees()).unwrap().count(), 0);
}

#[test]
fn a_clock_that_cannot_be_read_steadily_refuses_before_anything_is_made() {
    let fixture = Fixture::new("unsteady");
    let lifecycle = fixture.lifecycle();
    lifecycle.load().unwrap();
    fixture.clock.set_read_gap(1_000_000);
    assert_eq!(code(lifecycle.create(&fixture.spec())), "worktree.clock");
    assert_eq!(std::fs::read_dir(fixture.volume().worktrees()).unwrap().count(), 0);
    fixture.clock.set_read_gap(0);
    let id = lifecycle.create(&fixture.spec()).unwrap().record.id;
    // The guard needs the clock too.
    fixture.clock.set_read_gap(1_000_000);
    assert_eq!(code(lifecycle.remove(id, false)), "worktree.clock");
    assert_eq!(fixture.record_on_disk(id).unwrap().state, WorktreeState::Live);
}

#[test]
fn a_clock_step_under_the_guard_parks_instead_of_deleting() {
    /// A git that steps the clock back when the guard's status runs.
    #[derive(Debug)]
    struct Stepping(Arc<ManualClock>);
    impl GitRunner for Stepping {
        fn run(&self, call: &GitCall<'_>) -> Result<GitOutput, GitError> {
            if call.args.contains(&"status") {
                self.0.step_realtime(-5_000_000);
            }
            Ok(GitOutput { code: Some(0), stdout: Vec::new(), stderr: Vec::new() })
        }
    }
    let fixture = Fixture::new("guard-step");
    let lifecycle = Lifecycle::new(Deps {
        config: fixture.config.clone(),
        mounter: fixture.mounter.clone(),
        git: Arc::new(Stepping(fixture.clock.clone())),
        trees: fixture.trees.clone(),
        clock: fixture.clock.clone(),
        counters: fixture.counters.clone(),
        events: fixture.events.clone(),
    });
    let id = lifecycle.create(&fixture.spec()).unwrap().record.id;
    let removal = lifecycle.remove(id, false).unwrap();
    // The stamp cannot vouch: the record carries none.
    assert_eq!(fixture.record_on_disk(id).unwrap().guard_stamp, None);
    // The worktree may be kept, so git keeps seeing it and its branch.
    assert!(fixture.volume().gitdir(id).is_dir());
    assert_eq!(lifecycle.reap(&removal.reap.unwrap()).unwrap(), Reaped::Parked);
    assert!(fixture.volume().gitdir(id).is_dir());
    assert!(fixture.volume().upper(id).is_dir());
}

#[test]
fn salvage_copies_files_and_symlinks_and_refuses_a_used_destination() {
    let fixture = Fixture::new("salvage");
    let lifecycle = fixture.lifecycle();
    let id = lifecycle.create(&fixture.spec()).unwrap().record.id;
    fixture.write_work(id, "a/one");
    fixture.write_work(id, "new/two");
    std::os::unix::fs::symlink("one", fixture.volume().upper(id).join("a/link")).unwrap();

    let dest = fixture.dir.join("out");
    assert_eq!(salvage(&fixture.volume(), id, &dest).unwrap(), 3);
    assert_eq!(std::fs::read(dest.join("a/one")).unwrap(), b"work");
    assert_eq!(std::fs::read(dest.join("new/two")).unwrap(), b"work");
    assert_eq!(std::fs::read_link(dest.join("a/link")).unwrap(), Path::new("one"));
    // The `.git` file names a gitdir on the volume: not copied.
    assert!(!dest.join(".git").exists() && dest.join("b").is_dir());
    assert!(!dest.join(SALVAGE_DELETED).exists());
    assert_eq!(code(salvage(&fixture.volume(), id, &dest)), "worktree.destination_exists");
    let unknown = WorktreeId::from_bytes([1; 16]);
    assert_eq!(
        code(salvage(&fixture.volume(), unknown, &fixture.dir.join("x"))),
        "worktree.unknown"
    );

    // The record is found with no agent, by each kind of reference.
    let slot_root = &fixture.config.node.slot_root;
    for reference in [
        WorktreeRef::Id(id),
        WorktreeRef::Name(id.to_string()),
        WorktreeRef::Path(fixture.slot_path(0).join("a")),
    ] {
        assert_eq!(find_record(&fixture.volume(), slot_root, &reference).unwrap().id, id);
    }
    assert_eq!(
        code(find_record(&fixture.volume(), slot_root, &WorktreeRef::Id(unknown))),
        "worktree.unknown"
    );
    std::fs::write(fixture.volume().record(id), b"short").unwrap();
    assert_eq!(
        code(find_record(&fixture.volume(), slot_root, &WorktreeRef::Id(id))),
        "worktree.durable"
    );
}

#[test]
fn the_clock_of_the_fixture_is_the_one_the_lifecycle_reads() {
    // The stamp test depends on it.
    let fixture = Fixture::new("clock");
    assert_eq!(fixture.clock.realtime_ns(), 1_700_000_000_003_500_000);
    let created = fixture.lifecycle().create(&fixture.spec()).unwrap().record;
    assert_eq!(created.created_unix_ms, 1_700_000_000_003);
    assert_eq!(created.id.unix_ms(), 1_700_000_000_003);
}

#[test]
fn creations_in_parallel_take_their_own_ids_and_slots() {
    let fixture = Fixture::new("parallel");
    let lifecycle = fixture.lifecycle();
    lifecycle.load().unwrap();
    let created: Vec<Record> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    (0..6)
                        .map(|_| lifecycle.create(&fixture.spec()).unwrap().record)
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers.into_iter().flat_map(|worker| worker.join().unwrap()).collect()
    });
    let ids: std::collections::BTreeSet<WorktreeId> =
        created.iter().map(|record| record.id).collect();
    let slots: std::collections::BTreeSet<Slot> =
        created.iter().filter_map(|record| record.slot).collect();
    assert_eq!((ids.len(), slots.len()), (48, 48));
    assert_eq!(slots.iter().map(|slot| slot.number()).max(), Some(47));
    assert!(created.iter().all(|record| record.state == WorktreeState::Live));
    assert_eq!(fixture.counters.get(Counter::CreateCount), 48);
    // One name is given once, whoever asks first.
    let wins: usize = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| usize::from(lifecycle.create(&fixture.named("one")).is_ok())))
            .collect();
        workers.into_iter().map(|worker| worker.join().unwrap()).sum()
    });
    assert_eq!(wins, 1);
    assert_eq!(lifecycle.list().unwrap().len(), 49);
}

#[test]
fn an_overlay_alive_in_a_namespace_out_of_sight_condemns_instead_of_deleting() {
    for forced in [false, true] {
        let fixture = Fixture::new("out-of-sight");
        let lifecycle = fixture.lifecycle();
        let id = lifecycle.create(&fixture.spec()).unwrap().record.id;
        fixture.write_work(id, "a/work");
        fixture.work_is_past(id);
        // A process copied the mount table for itself while the worktree
        // was mounted: the unmount here succeeds and its overlay lives.
        let upper = fixture.volume().upper(id);
        fixture.mounter.set_upper_in_use(&upper, true);
        let removal = lifecycle.remove(id, forced).unwrap();
        assert!(!removal.condemned);
        // The slot goes to another worktree before the reaper runs.
        let next = lifecycle.create(&fixture.spec()).unwrap().record;
        assert_eq!(next.slot, Slot::new(0));
        let job = removal.reap.unwrap();
        assert_eq!(lifecycle.reap(&job).unwrap(), Reaped::Condemned);
        // The condemned record named that slot, and what is mounted
        // there now is not its own: left alone.
        assert!(fixture.mounted(0));
        assert!(!fixture.mounter.calls().iter().any(|call| call.starts_with("detach ")));
        assert_eq!(lifecycle.create(&fixture.spec()).unwrap().record.slot, Slot::new(1));
        let record = fixture.record_on_disk(id).unwrap();
        assert_eq!(
            (record.state, record.slot, record.deleting),
            (WorktreeState::Condemned, None, false)
        );
        assert_eq!(std::fs::read(upper.join("a/work")).unwrap(), b"work");
        assert!(!fixture.hold_mounted(id));
        // Whoever uses that overlay can still run git in it.
        assert!(fixture.volume().gitdir(id).is_dir());
        assert_eq!(fixture.counters.get(Counter::RemoveCondemned), 1);
        // Asked again, the answer is the same, and nothing is deleted
        // while that overlay lives.
        assert_eq!(lifecycle.reap(&job).unwrap(), Reaped::Condemned);
        assert_eq!(lifecycle.delete_condemned().unwrap(), 0);
        assert!(upper.is_dir());
        // After a boot no overlay is alive anywhere, and the kernel is
        // not even asked.
        fixture.clock.reboot();
        fixture.mounter.reboot();
        fixture.mounter.set_upper_in_use(&upper, true);
        let booted = fixture.lifecycle();
        booted.load().unwrap();
        assert_eq!(booted.delete_condemned().unwrap(), 1);
        fixture.assert_gone(id);
        assert_eq!(booted.list().unwrap().len(), 2);
    }
}

/// A record of an owner that the user namespace of the process does not
/// map (a volume made outside the namespace, or on another node) is
/// refused by attach, in the reply. Nothing is mounted and nothing of
/// the worktree is touched, also for a record in state `creating`, which
/// attach otherwise repairs or undoes. With the owner mapped the same
/// records are mounted.
#[test]
fn attach_refuses_a_record_of_an_unmapped_owner_and_touches_nothing() {
    let fixture = Fixture::new("attach-owner");
    let created = fixture.lifecycle().create(&fixture.named("one")).unwrap().record;
    let id = created.id;
    fixture.write_work(id, "kept.txt");
    let view = (fixture.view.uid, fixture.view.gid);
    // Root of a namespace of one identity that is not the record's.
    let elsewhere = (view.0 + 1, view.1 + 1);
    let namespace = || Owners {
        root: true,
        own: elsewhere,
        map: hr_common::IdMap::one(elsewhere.0, elsewhere.1),
    };
    let files = |fixture: &Fixture| {
        let mut found = Vec::new();
        let mut dirs = vec![fixture.volume().worktree(id)];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().map(Result::unwrap) {
                if entry.file_type().unwrap().is_dir() {
                    dirs.push(entry.path());
                } else {
                    found.push((entry.path(), std::fs::read(entry.path()).unwrap()));
                }
            }
        }
        found.sort();
        found
    };

    for state in [WorktreeState::Live, WorktreeState::Creating] {
        // The process is gone and so are its mounts; the record is as
        // the other node left it.
        fixture.mounter.reboot();
        let on_disk = Record { state, ..created.clone() };
        std::fs::write(fixture.volume().record(id), on_disk.encode()).unwrap();
        let lifecycle = fixture.lifecycle();
        lifecycle.load().unwrap();
        lifecycle.state().owners = namespace();
        let before = files(&fixture);
        let calls = fixture.mounter.calls().len();

        for asked in [None, Some(id)] {
            let outcomes = lifecycle.attach(asked).unwrap();
            let [Attached::Refused(refused, why)] = &outcomes[..] else {
                panic!("{state:?}: {outcomes:?}")
            };
            assert_eq!(*refused, id);
            assert!(why.starts_with("worktree.owner_unmapped: "), "{state:?}: {why}");
            assert!(why.contains(&format!("{}:{}", view.0, view.1)), "{why}");
        }
        assert!(!fixture.mounted(0), "{state:?}");
        assert_eq!(fixture.record_on_disk(id).unwrap(), on_disk);
        assert_eq!(files(&fixture), before, "{state:?}: the worktree was touched");
        let asked: Vec<String> = fixture.mounter.calls()[calls..].to_vec();
        assert!(
            !asked
                .iter()
                .any(|call| call.starts_with("mount ") || call.starts_with("strip_origin")),
            "{state:?}: {asked:?}"
        );
        // And no fork reaches it: it is not mounted.
        assert!(lifecycle.fork(id, None, Some("copy"), None).is_err());

        // Where the owner exists the same record is mounted, with its
        // work (a `creating` record that holds work is repaired).
        let lifecycle = fixture.lifecycle();
        lifecycle.load().unwrap();
        let outcomes = lifecycle.attach(None).unwrap();
        assert!(matches!(&outcomes[..], [Attached::Mounted(_)]), "{state:?}: {outcomes:?}");
        assert!(fixture.mounted(0));
        assert!(fixture.volume().upper(id).join("kept.txt").is_file());
    }
}

/// Who files are given to and git runs as, for each kind of process:
/// real root, a user who is not root, the root of a user namespace of
/// one identity (an unprivileged one-identity user namespace), and the root of a
/// namespace a setuid helper mapped several ids into.
#[test]
fn owners_follow_the_user_namespace_of_the_process() {
    use hr_common::IdMap;

    let alice = (1000, 1000);
    // Real root gives to anyone, its own identity included, as ever.
    let real_root = Owners { root: true, own: (0, 0), map: IdMap::all() };
    assert_eq!(real_root.give(alice), Some(alice));
    assert_eq!(real_root.give((0, 0)), Some((0, 0)));
    assert!(real_root.check(alice).is_ok() && real_root.check((65534, 65534)).is_ok());
    // A user who is not root gives nothing away and names no owner.
    let user = Owners { root: false, own: alice, map: IdMap::all() };
    assert_eq!((user.give(alice), user.give((7, 7))), (None, None));
    assert!(user.check((7, 7)).is_ok());
    assert_eq!(Owners::none().give(alice), None);
    // One identity: that owner is the process, so nothing changes
    // hands; any other does not exist and is refused.
    let namespace = Owners { root: true, own: (0, 0), map: IdMap::one(0, 0) };
    assert_eq!(namespace.give((0, 0)), None);
    assert!(namespace.check((0, 0)).is_ok());
    for other in [alice, (0, 1000), (1000, 0), (65534, 65534)] {
        let refused = namespace.check(other).unwrap_err();
        assert_eq!(
            (refused.kind(), refused.code()),
            (hr_common::ErrorKind::Unsupported, "worktree.owner_unmapped"),
            "{other:?}"
        );
        assert!(refused.to_string().contains(&format!("{}:{}", other.0, other.1)), "{refused}");
    }
    // Several mapped ids: a mapped owner other than the process's own
    // is given to, an unmapped one is refused.
    let ranges = "0 1000 1\n1 100000 65536\n";
    let helper = Owners { root: true, own: (0, 0), map: IdMap::parse(ranges, ranges).unwrap() };
    assert_eq!((helper.give((0, 0)), helper.give(alice)), (None, Some(alice)));
    assert!(helper.check(alice).is_ok() && helper.check((70_000, 1)).is_err());
}
