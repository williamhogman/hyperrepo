//! Damage in the stores, and the stores' maintenance.
//!
//! Ingest stops a walk at every tree the store holds, on the strength of
//! the closure rule: a tree record implies everything below it. Damage
//! breaks that rule from below, so a store that lost data must not go on
//! answering "this commit is present". These tests damage a store in the
//! ways hr-store can be damaged and require ingest to notice, to say so,
//! and to put back what the source repository still has.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::path::{Path, PathBuf};

use hr_core::{ContentId, Oid};
use hr_ingest::{IngestError, IngestStats, IngestStore, Ingester, LfsPolicy, SourceRepo};

use common::{
    Closure, Repo, assert_store_equals_git, compare_with_git, content, options, without_children,
    write,
};

/// Two commits: a tree with files at two depths, then one edited file.
fn history(repo: &Repo) -> Vec<Oid> {
    repo.commit_all(&[
        vec![
            write("a.txt", content(1, 3000)),
            write("dir/b.txt", content(2, 3000)),
            write("dir/deep/c.txt", content(3, 3000)),
            write("other/d.txt", content(4, 3000)),
        ],
        vec![write("dir/deep/c.txt", content(5, 3000))],
    ])
}

fn open(root: &Path) -> IngestStore {
    without_children(|| IngestStore::open(root, LfsPolicy::Pointer).unwrap())
}

fn files_with(dir: &Path, extension: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == extension))
        .collect();
    found.sort();
    found
}

fn flip(path: &Path, from_end: usize) {
    let mut bytes = std::fs::read(path).unwrap();
    let at = bytes.len() - from_end;
    bytes[at] ^= 0x01;
    std::fs::write(path, bytes).unwrap();
}

fn serves(store: &IngestStore, repo: &Repo, commit: &Oid) -> bool {
    compare_with_git(store, repo, commit, &common::Resolved::new()).is_empty()
}

fn nothing_new(stats: &IngestStats) -> bool {
    stats.commits_present == stats.commits
        && stats.trees_read == 0
        && stats.blobs_read == 0
        && stats.trees_inserted == 0
        && stats.blobs_inserted == 0
}

/// A segment that fails its checks is set aside at open and takes its
/// blobs with it, below trees the store still holds. The open says so,
/// the store stays in repair across restarts, every ingest walks its
/// commit in full, and the owner ends the repair.
#[test]
fn a_store_that_lost_a_segment_is_repaired_and_says_so() {
    let repo = Repo::init("repair-segment");
    let commits = history(&repo);
    let root = repo.beside("store");
    let source = SourceRepo::open(&repo.path()).unwrap();
    {
        let store = open(&root);
        assert!(store.damage().is_empty() && !store.needs_repair());
        let mut ingester = Ingester::new(&source, &store, options(1));
        for commit in &commits {
            ingester.ingest_commit(commit).unwrap();
        }
    }
    // The first commit's segment loses its trailer checksum.
    let segments = files_with(&root.join("blobs"), "seg");
    assert_eq!(segments.len(), 2, "one segment per commit, no compaction by ingest");
    flip(&segments[0], 20);

    let store = open(&root);
    assert_eq!(store.damage().blob_files.len(), 1, "{:?}", store.damage());
    assert!(store.damage().tree_files.is_empty() && store.damage().unreadable_trees.is_empty());
    assert!(store.needs_repair());
    assert!(root.join("REPAIR").is_file());
    assert!(!serves(&store, &repo, &commits[0]), "the damage took blobs of the first commit");
    drop(store);

    // A restart finds nothing new to set aside, and still knows.
    let store = open(&root);
    assert!(store.damage().is_empty(), "the file was set aside by the open before");
    assert!(store.needs_repair(), "the marker outlives the process that wrote it");

    // The tip first: its own blob is intact, the three it shares with
    // the first commit are gone. A walk that stopped at held trees would
    // read nothing; the repair walk reads every tree and finds them.
    let mut ingester = Ingester::new(&source, &store, options(2));
    let tip = ingester.ingest_commit(&commits[1]).unwrap();
    let closure = Closure::of(&repo, &commits[1]);
    assert_eq!(tip.commits_present, 0);
    assert_eq!(tip.trees_read, closure.trees.len() as u64);
    assert_eq!((tip.trees_inserted, tip.blobs_inserted), (0, 3), "three blobs put back");
    assert_store_equals_git(&store, &repo, &commits[1]);
    // The other commit still lacks its own version of the edited file.
    assert!(!serves(&store, &repo, &commits[0]));
    let first = ingester.ingest_commit(&commits[0]).unwrap();
    assert_eq!((first.trees_inserted, first.blobs_inserted), (0, 1));
    for commit in &commits {
        assert_store_equals_git(&store, &repo, commit);
    }

    // Every commit the store serves is whole again; its owner says so,
    // and ingest goes back to stopping at what the store holds.
    store.mark_repaired().unwrap();
    assert!(!store.needs_repair() && !root.join("REPAIR").exists());
    assert!(nothing_new(&ingester.ingest_commit(&commits[1]).unwrap()));
    drop(ingester);
    drop(store);
    let store = open(&root);
    assert!(store.damage().is_empty() && !store.needs_repair());
    store.blobs().snapshot().verify(1).unwrap();
}

/// One bit inside a tree record: the run opens (records are checked when
/// they are read), so nothing is set aside. The open finds the tree that
/// no longer reads, and the next ingest stores it again.
#[test]
fn a_tree_record_that_does_not_read_is_found_at_open_and_stored_again() {
    let repo = Repo::init("repair-tree");
    let commits = history(&repo);
    let root = repo.beside("store");
    let source = SourceRepo::open(&repo.path()).unwrap();
    {
        let store = open(&root);
        Ingester::new(&source, &store, options(1)).ingest_commit(&commits[0]).unwrap();
    }
    // The last record of the run: the deepest tree, far below the root.
    let runs = files_with(&root.join("trees"), "run");
    assert_eq!(runs.len(), 1);
    flip(&runs[0], 20);

    let store = open(&root);
    assert_eq!(store.damage().unreadable_trees.len(), 1, "{:?}", store.damage());
    let damaged = store.damage().unreadable_trees[0];
    assert!(Closure::of(&repo, &commits[0]).trees.contains(&damaged));
    assert_ne!(damaged, repo.tree_of(&commits[0]), "the root itself still reads");
    assert!(store.needs_repair());
    assert!(store.trees().snapshot().get(&damaged).is_err());

    let mut ingester = Ingester::new(&source, &store, options(1));
    let stats = ingester.ingest_commit(&commits[0]).unwrap();
    assert_eq!((stats.trees_inserted, stats.blobs_inserted), (1, 0));
    assert_store_equals_git(&store, &repo, &commits[0]);
    store.mark_repaired().unwrap();
    drop(ingester);
    drop(store);
    // The damaged copy is still in its run beside the new one; it is not
    // a tree that cannot be read, and the store opens healthy.
    let store = open(&root);
    assert!(store.damage().is_empty() && !store.needs_repair());
    // A compaction that merges the two runs keeps the copy that reads
    // and reports the other. (The tiered rule leaves a small run beside
    // a large one, so the merge is asked for by name here.)
    let merged = store.trees().compact_all().unwrap();
    assert_eq!((merged.dropped_damaged, merged.lost_trees), (1, 0), "{merged:?}");
    assert!(!store.maintain().unwrap().lost_data() && !store.needs_repair());
    assert_store_equals_git(&store, &repo, &commits[0]);
}

/// Damage that no open can see: one bit of a frame inside a segment that
/// is otherwise whole. Reads of that blob fail closed. `ingest_commit`
/// has no reason to look below the trees it holds; `repair_commit` takes
/// nothing on trust and puts the blob back.
#[test]
fn repair_commit_puts_back_a_blob_whose_frame_does_not_read() {
    let repo = Repo::init("repair-frame");
    let commits = history(&repo);
    let root = repo.beside("store");
    let source = SourceRepo::open(&repo.path()).unwrap();
    {
        let store = open(&root);
        Ingester::new(&source, &store, options(1)).ingest_commit(&commits[0]).unwrap();
    }
    // The first frame starts right after the 24-byte prelude and its
    // 64-byte header: a bit of its stored bytes.
    let segment = &files_with(&root.join("blobs"), "seg")[0];
    let mut bytes = std::fs::read(segment).unwrap();
    bytes[24 + 64 + 10] ^= 0x01;
    std::fs::write(segment, bytes).unwrap();

    let store = open(&root);
    assert!(store.damage().is_empty() && !store.needs_repair());
    let closure = Closure::of(&repo, &commits[0]);
    let mut out = Vec::new();
    let unreadable: Vec<&Oid> = closure
        .blobs
        .iter()
        .filter(|oid| store.blobs().get(&ContentId::Blob(**oid), &mut out).is_err())
        .collect();
    assert_eq!(unreadable.len(), 1, "exactly one blob fails, and fails closed");

    let mut ingester = Ingester::new(&source, &store, options(1));
    assert!(nothing_new(&ingester.ingest_commit(&commits[0]).unwrap()));
    assert!(!serves(&store, &repo, &commits[0]));

    let stats = ingester.repair_commit(&commits[0]).unwrap();
    assert_eq!(stats.trees_read, closure.trees.len() as u64);
    assert_eq!((stats.trees_inserted, stats.blobs_inserted, stats.blobs_read), (0, 1, 1));
    assert_store_equals_git(&store, &repo, &commits[0]);
    // A second repair finds everything in place.
    let again = ingester.repair_commit(&commits[0]).unwrap();
    assert_eq!((again.trees_inserted, again.blobs_inserted, again.blobs_read), (0, 0, 0));
}

/// Ingest leaves the stores as its batches wrote them; `maintain` is the
/// one place they are compacted, and its cost follows what was added.
#[test]
fn maintenance_is_the_owners_call_and_compacts_both_stores() {
    let repo = Repo::init("maintain");
    let changes: Vec<Vec<common::Change>> = (0..12u64)
        .map(|i| vec![write(format!("dir{}/f{i}.txt", i % 3), content(i, 2000))])
        .collect();
    let commits = repo.commit_all(&changes);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = open(&repo.beside("store"));
    let mut ingester = Ingester::new(&source, &store, options(1));
    for commit in &commits {
        ingester.ingest_commit(commit).unwrap();
    }
    // One run and one segment per commit: no compaction rode along.
    assert_eq!(store.trees().stats().runs, commits.len());
    let blobs = store.blobs().stats();
    assert_eq!((blobs.segments, blobs.unindexed_segments, blobs.index_runs), (12, 12, 0));

    let done = store.maintain().unwrap();
    assert!(done.trees.merged_runs >= 2 && done.blobs.index_rebuilt, "{done:?}");
    assert_eq!(done.blobs.indexed_blobs, 12);
    assert!(!done.lost_data() && !store.needs_repair());
    assert!(store.trees().stats().runs < commits.len());
    let blobs = store.blobs().stats();
    assert_eq!((blobs.unindexed_segments, blobs.index_runs), (0, 1));
    for commit in &commits {
        assert_store_equals_git(&store, &repo, commit);
    }
    // Nothing new: nothing to do, in either store.
    let idle = store.maintain().unwrap();
    assert_eq!((idle.trees.merged_runs, idle.blobs.index_rebuilt), (0, false), "{idle:?}");

    // One more commit: the next maintenance indexes its one blob and
    // leaves the index over the first twelve alone.
    let extra = repo.commit(vec![write("dir0/extra.txt", content(99, 2000))]);
    ingester.ingest_commit(&extra).unwrap();
    let done = store.maintain().unwrap();
    assert_eq!((done.blobs.indexed_blobs, done.blobs.merged_index_runs), (1, 0), "{done:?}");
    assert_store_equals_git(&store, &repo, &extra);
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// While this lives, the store under `root` cannot write its `REPAIR`
/// marker: a directory stands where the marker's temporary file goes,
/// which stops a process of any user, root included.
struct NoMarker(PathBuf);

impl NoMarker {
    fn at(root: &Path) -> NoMarker {
        let path = root.join(format!("REPAIR.tmp-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        NoMarker(path)
    }
}

impl Drop for NoMarker {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// The order at an open: the loss is recorded first and the damaged file
/// set aside second. An open that cannot write the marker fails and
/// leaves the damaged file where the next open finds it again.
#[test]
fn damage_is_recorded_before_anything_is_set_aside() {
    let repo = Repo::init("repair-order");
    let commits = history(&repo);
    let root = repo.beside("store");
    let source = SourceRepo::open(&repo.path()).unwrap();
    {
        let store = open(&root);
        Ingester::new(&source, &store, options(1)).ingest_commit(&commits[0]).unwrap();
    }
    flip(&files_with(&root.join("blobs"), "seg")[0], 20);
    let before = names_in(&root.join("blobs"));
    {
        let _obstacle = NoMarker::at(&root);
        let refused = without_children(|| IngestStore::open(&root, LfsPolicy::Pointer).map(|_| ()));
        assert!(refused.is_err(), "an open that cannot record the damage fails");
    }
    assert_eq!(
        names_in(&root.join("blobs")),
        before,
        "nothing is set aside before the loss is recorded"
    );
    assert!(!root.join("REPAIR").exists());

    let store = open(&root);
    assert_eq!(store.damage().blob_files.len(), 1, "{:?}", store.damage());
    assert!(store.needs_repair() && root.join("REPAIR").is_file());
    let stats = Ingester::new(&source, &store, options(1)).ingest_commit(&commits[0]).unwrap();
    assert_eq!((stats.commits_present, stats.blobs_inserted), (0, 4));
    assert_store_equals_git(&store, &repo, &commits[0]);
}

/// An open that is refused for another reason (the store belongs to the
/// other LFS policy) either changes nothing or has recorded the loss:
/// the next open knows that the store lost data.
#[test]
fn an_open_that_is_refused_does_not_forget_the_damage() {
    let repo = Repo::init("repair-refused");
    let commits = history(&repo);
    let root = repo.beside("store");
    let source = SourceRepo::open(&repo.path()).unwrap();
    {
        let store = open(&root);
        Ingester::new(&source, &store, options(1)).ingest_commit(&commits[0]).unwrap();
    }
    flip(&files_with(&root.join("blobs"), "seg")[0], 20);
    let before = names_in(&root.join("blobs"));
    let other = LfsPolicy::Resolve { lfs_dir: repo.git_dir().join("lfs") };
    let refused = without_children(|| IngestStore::open(&root, other).map(|_| ()));
    assert!(matches!(refused, Err(IngestError::PolicyMismatch { .. })), "{refused:?}");
    assert!(
        root.join("REPAIR").is_file() || names_in(&root.join("blobs")) == before,
        "a file was set aside and nothing says so: {:?}",
        names_in(&root.join("blobs"))
    );

    let store = open(&root);
    assert!(store.needs_repair(), "damage {:?}", store.damage());
    let stats = Ingester::new(&source, &store, options(1)).ingest_commit(&commits[0]).unwrap();
    assert_eq!((stats.commits_present, stats.blobs_inserted), (0, 4));
    assert_store_equals_git(&store, &repo, &commits[0]);
}

/// A compaction finds a damaged frame and drops it for good. The store
/// goes into repair. When the marker cannot be written the call fails,
/// the process still knows, no ingest answers "present" until the loss
/// is on disk, and the next open knows too.
#[test]
fn a_loss_found_by_maintenance_is_remembered_also_when_the_marker_cannot_be_written() {
    for marker_fails in [false, true] {
        let repo = Repo::init(&format!("repair-maintain-{marker_fails}"));
        let commits = history(&repo);
        let root = repo.beside("store");
        let source = SourceRepo::open(&repo.path()).unwrap();
        {
            let store = open(&root);
            let mut ingester = Ingester::new(&source, &store, options(1));
            for commit in &commits {
                ingester.ingest_commit(commit).unwrap();
            }
        }
        // A bit of the stored bytes of the first frame of the first
        // segment: the segment passes its own checks, the frame does not.
        let segment = &files_with(&root.join("blobs"), "seg")[0];
        let mut bytes = std::fs::read(segment).unwrap();
        bytes[24 + 64 + 10] ^= 0x01;
        std::fs::write(segment, bytes).unwrap();

        let store = open(&root);
        assert!(store.damage().is_empty() && !store.needs_repair(), "no open can see this");
        let mut ingester = Ingester::new(&source, &store, options(1));
        if marker_fails {
            let obstacle = NoMarker::at(&root);
            assert!(store.maintain().is_err(), "the loss could not be recorded");
            assert!(store.needs_repair(), "the process that found the loss knows of it");
            let refused = ingester.ingest_commit(&commits[0]);
            assert!(refused.is_err(), "no answer while the loss is not on disk: {refused:?}");
            drop(obstacle);
        } else {
            let done = store.maintain().unwrap();
            assert_eq!(done.blobs.dropped_damaged, 1, "{done:?}");
            assert!(done.lost_data() && store.needs_repair());
            assert!(root.join("REPAIR").is_file());
        }
        let stats = ingester.ingest_commit(&commits[0]).unwrap();
        assert_eq!(
            (stats.commits_present, stats.blobs_inserted),
            (0, 1),
            "marker fails: {marker_fails}"
        );
        assert!(root.join("REPAIR").is_file());
        for commit in &commits {
            assert!(serves(&store, &repo, commit), "marker fails: {marker_fails}");
        }
        drop(ingester);
        drop(store);
        let store = open(&root);
        assert!(store.needs_repair(), "the next open knows, marker fails: {marker_fails}");
    }
}

/// While the store needs repair, a range walks every commit in full and
/// puts back what is missing, as `ingest_commit` does.
#[test]
fn a_range_walks_every_commit_in_full_while_the_store_needs_repair() {
    let repo = Repo::init("repair-range");
    let commits = history(&repo);
    let root = repo.beside("store");
    let source = SourceRepo::open(&repo.path()).unwrap();
    {
        let store = open(&root);
        Ingester::new(&source, &store, options(1)).ingest_range(None, &commits[1]).unwrap();
    }
    for segment in files_with(&root.join("blobs"), "seg") {
        flip(&segment, 20);
    }
    let store = open(&root);
    assert!(store.needs_repair());
    assert!(!serves(&store, &repo, &commits[0]) && !serves(&store, &repo, &commits[1]));
    let mut all = Closure::of(&repo, &commits[0]);
    all.extend(&Closure::of(&repo, &commits[1]));
    let stats = Ingester::new(&source, &store, options(1)).ingest_range(None, &commits[1]).unwrap();
    assert_eq!((stats.commits, stats.commits_present), (2, 0));
    assert_eq!(stats.trees_read, all.trees.len() as u64, "every tree of both commits");
    assert_eq!((stats.trees_inserted, stats.blobs_inserted), (0, all.blobs.len() as u64));
    for commit in &commits {
        assert_store_equals_git(&store, &repo, commit);
    }
}

/// A store in which a compaction has just found a loss that could not
/// be recorded: `maintain` failed, the process knows, the marker is not
/// on disk. `check` runs while the marker still cannot be written. Then
/// the obstacle goes and the store is closed without another call.
/// Returns the repository (which owns the directory) and the store root.
fn after_an_unrecorded_loss(
    label: &str,
    check: impl FnOnce(&[Oid], &IngestStore, &mut Ingester<'_>),
) -> (Repo, PathBuf) {
    let repo = Repo::init(label);
    let commits = history(&repo);
    let root = repo.beside("store");
    let source = SourceRepo::open(&repo.path()).unwrap();
    {
        let store = open(&root);
        let mut ingester = Ingester::new(&source, &store, options(1));
        for commit in &commits {
            ingester.ingest_commit(commit).unwrap();
        }
    }
    // As in the test above: a frame that fails inside a whole segment.
    let segment = &files_with(&root.join("blobs"), "seg")[0];
    let mut bytes = std::fs::read(segment).unwrap();
    bytes[24 + 64 + 10] ^= 0x01;
    std::fs::write(segment, bytes).unwrap();

    let store = open(&root);
    assert!(store.damage().is_empty() && !store.needs_repair(), "no open can see this");
    let mut ingester = Ingester::new(&source, &store, options(1));
    let obstacle = NoMarker::at(&root);
    assert!(store.maintain().is_err(), "the loss could not be recorded");
    assert!(store.needs_repair() && !root.join("REPAIR").exists());
    check(&commits, &store, &mut ingester);
    assert!(!root.join("REPAIR").exists(), "the marker could not be written yet");
    // Nothing was put back by a call that should not have answered.
    assert!(!serves(&store, &repo, &commits[0]));
    drop(obstacle);
    drop(ingester);
    drop(store);
    (repo, root)
}

/// While a loss is not on disk, a call that would answer fails with the
/// error of the marker.
fn cannot_record<T: std::fmt::Debug>(result: &Result<T, IngestError>, call: &str) {
    assert!(matches!(result, Err(IngestError::Io { .. })), "{call}: {result:?}");
}

/// A loss that a compaction found and that is not on disk stops every
/// call that would answer, not only `ingest_commit`: here a range. The
/// marker is tried first and the call fails while it cannot be written.
#[test]
fn a_range_does_not_answer_while_a_loss_is_not_on_disk() {
    after_an_unrecorded_loss("repair-unrecorded-range", |commits, _, ingester| {
        cannot_record(&ingester.ingest_range(None, &commits[1]), "ingest_range");
    });
}

/// The same for a repair walk.
#[test]
fn a_repair_walk_does_not_answer_while_a_loss_is_not_on_disk() {
    after_an_unrecorded_loss("repair-unrecorded-walk", |commits, _, ingester| {
        cannot_record(&ingester.repair_commit(&commits[0]), "repair_commit");
    });
}

/// The same for the next maintenance: it does not compact again over a
/// loss that nothing on disk records.
#[test]
fn maintenance_does_not_go_on_while_a_loss_is_not_on_disk() {
    after_an_unrecorded_loss("repair-unrecorded-maintain", |_, store, _| {
        cannot_record(&store.maintain(), "maintain");
    });
}

/// When the store is closed the marker is tried one last time: no call
/// is made between the failed maintenance and the end of the store, and
/// the next open knows of the loss all the same.
#[test]
fn a_loss_is_recorded_when_the_store_is_closed_if_it_could_not_be_before() {
    let (_repo, root) = after_an_unrecorded_loss("repair-unrecorded-close", |_, _, _| {});
    assert!(root.join("REPAIR").is_file(), "the last try, when the store is closed");
    let store = open(&root);
    assert!(store.needs_repair(), "the next open knows");
}

/// Rule 8 for the tree store: a tree run that fails its checks is
/// recorded first and set aside second, it is named in the damage of
/// the open, and the ingests that follow put its trees back.
#[test]
fn a_tree_run_that_fails_its_checks_is_recorded_then_set_aside() {
    let repo = Repo::init("repair-tree-run");
    let commits = history(&repo);
    let root = repo.beside("store");
    let source = SourceRepo::open(&repo.path()).unwrap();
    {
        let store = open(&root);
        let mut ingester = Ingester::new(&source, &store, options(1));
        for commit in &commits {
            ingester.ingest_commit(commit).unwrap();
        }
    }
    let runs = files_with(&root.join("trees"), "run");
    assert_eq!(runs.len(), 2, "one run per commit, no compaction by ingest");
    // One bit of the first run's header.
    let mut bytes = std::fs::read(&runs[0]).unwrap();
    bytes[9] ^= 0x01;
    std::fs::write(&runs[0], bytes).unwrap();
    let before = names_in(&root.join("trees"));
    {
        let _obstacle = NoMarker::at(&root);
        let refused = without_children(|| IngestStore::open(&root, LfsPolicy::Pointer).map(|_| ()));
        assert!(refused.is_err(), "an open that cannot record the damage fails");
    }
    assert_eq!(names_in(&root.join("trees")), before, "nothing is set aside before the record");
    assert!(!root.join("REPAIR").exists());

    let store = open(&root);
    assert_eq!(store.damage().tree_files.len(), 1, "{:?}", store.damage());
    assert!(store.damage().blob_files.is_empty(), "{:?}", store.damage());
    assert!(store.needs_repair() && root.join("REPAIR").is_file());
    let after = names_in(&root.join("trees"));
    assert!(after.iter().any(|name| name.ends_with(".damaged")), "{after:?}");
    assert!(!serves(&store, &repo, &commits[0]), "the run took the first commit's trees with it");
    let mut ingester = Ingester::new(&source, &store, options(1));
    let first = ingester.ingest_commit(&commits[0]).unwrap();
    assert_eq!(first.commits_present, 0);
    assert!(first.trees_inserted > 0, "{first:?}");
    ingester.ingest_commit(&commits[1]).unwrap();
    for commit in &commits {
        assert_store_equals_git(&store, &repo, commit);
    }
}

/// What no open can see, pinned: a store file that is gone. A crash of
/// the stores does not remove a published file, so this is damage from
/// outside, and nothing in a store lists the files it should have. The
/// open finds no damage and `ingest_commit` reports the commit present;
/// the store does not hold the lost blobs and never shows other bytes
/// for them; `repair_commit` puts them back.
#[test]
fn a_segment_file_that_is_gone_is_seen_by_no_open_and_put_back_by_a_repair_walk() {
    let repo = Repo::init("repair-gone");
    let commits = history(&repo);
    let root = repo.beside("store");
    let source = SourceRepo::open(&repo.path()).unwrap();
    {
        let store = open(&root);
        let mut ingester = Ingester::new(&source, &store, options(1));
        for commit in &commits {
            ingester.ingest_commit(commit).unwrap();
        }
    }
    std::fs::remove_file(&files_with(&root.join("blobs"), "seg")[0]).unwrap();

    let store = open(&root);
    assert!(store.damage().is_empty() && !store.needs_repair(), "no open can see this");
    let mut ingester = Ingester::new(&source, &store, options(1));
    assert!(nothing_new(&ingester.ingest_commit(&commits[0]).unwrap()), "reported present");
    let closure = Closure::of(&repo, &commits[0]);
    let lost =
        closure.blobs.iter().filter(|blob| !store.blobs().contains(&ContentId::Blob(**blob)));
    assert_eq!(lost.count(), 4, "the first commit's four blobs went with the file");
    // Whatever the store still answers is what git has: the differences
    // are blobs that are not there, never other content.
    let differences = compare_with_git(&store, &repo, &commits[0], &common::Resolved::new());
    assert!(!differences.is_empty());
    for difference in &differences {
        assert!(difference.contains("is not in the store"), "{difference}");
    }

    let repaired = ingester.repair_commit(&commits[0]).unwrap();
    assert_eq!((repaired.trees_inserted, repaired.blobs_inserted), (0, 4));
    ingester.repair_commit(&commits[1]).unwrap();
    for commit in &commits {
        assert_store_equals_git(&store, &repo, commit);
    }
}
