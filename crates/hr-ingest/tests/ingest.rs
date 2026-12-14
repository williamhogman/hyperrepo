//! Ingest against stock git: after an ingest the store answers for every
//! path of the commit exactly as git does, a second ingest does nothing,
//! and a commit ingested after its parent costs what the commit changed.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use hr_core::{ContentId, Mode, Oid};
use hr_ingest::{
    IngestError, IngestOptions, IngestStats, IngestStore, Ingester, LfsPolicy, SourceRepo,
};
use hr_store::StoreError;

use common::{
    Change, Closure, Op, Repo, Resolved, assert_reads_equal, assert_store_equals_git,
    compare_with_git, content, delete, options, store_files, without_children, write, write_mode,
};

/// A commit with every kind of entry and name the monorepo has and some
/// it must never choke on: executables, symlinks, a submodule, an empty
/// file, files that compress and files that do not, names that are not
/// UTF-8 or differ only in case, names around git's directory ordering,
/// equal content at two paths, and an equal subtree at two paths.
fn varied_tree() -> Vec<Change> {
    vec![
        write("README.md", "# fixture\n"),
        write("src/main.rs", content(1, 3000)),
        write("src/lib/mod.rs", content(2, 700)),
        write("deep/a/b/c/d/e/file", "deep\n"),
        write("empty", ""),
        write("big.bin", content(3, 300_000)),
        write("big.txt", content(4, 200_000)),
        write_mode("run.sh", 0o100_755, "#!/bin/sh\necho hi\n"),
        write_mode("bin/tool", 0o100_755, content(6, 5000)),
        write_mode("link", 0o120_000, "src/main.rs"),
        // A directory `d` sorts as `d/`: after `d-x` and `d.y`, before `d0`.
        write("d/inner.txt", "inner\n"),
        write("d-x", "sorts before d/\n"),
        write("d.y", "sorts before d/ too\n"),
        write("d0", "sorts after d/\n"),
        write(b"caf\xe9.txt", "latin-1 name\n"),
        write(b"\xff\xfe/bin\x80", "no encoding at all\n"),
        write("sp ace/\u{e9}t\u{e9}.txt", "utf-8 name\n"),
        write("new\nline/tab\there", "control characters\n"),
        write("UPPER", "case differs\n"),
        write("upper", "case differs too\n"),
        write("dup/one", "the same bytes twice\n"),
        write("dup/two", "the same bytes twice\n"),
        write("copy1/x.txt", "an equal subtree\n"),
        write("copy2/x.txt", "an equal subtree\n"),
        Change {
            path: b"vendor/lib".to_vec(),
            op: Op::Gitlink("1234567890123456789012345678901234567890".parse().unwrap()),
        },
    ]
}

fn open(repo: &Repo, name: &str) -> IngestStore {
    IngestStore::open(&repo.beside(name), LfsPolicy::Pointer).unwrap()
}

#[test]
fn every_path_of_a_commit_resolves_as_git_has_it() {
    let repo = Repo::init("paths");
    let first = repo.commit(varied_tree());
    // The first commit goes into a pack; the second one changes a large
    // file a little, so that repacking stores it as a delta; the third
    // stays loose. Ingest then reads whole, deltified and loose objects.
    repo.git(&["repack", "-a", "-d", "-q"], b"");
    let mut edited = content(4, 200_000);
    edited.extend_from_slice(b"one more line\n");
    let second =
        repo.commit(vec![write("big.txt", edited), write("src/main.rs", content(5, 3100))]);
    repo.git(&["repack", "-a", "-d", "-q", "--window=10", "--depth=10"], b"");
    let third = repo.commit(vec![
        write("src/new.rs", content(7, 500)),
        delete("d/inner.txt"),
        write_mode("run.sh", 0o100_644, "#!/bin/sh\necho hi\n"),
    ]);
    assert_eq!(repo.first_parents("main"), [first, second, third]);
    let before = repo.fingerprint();
    let expected = Closure::of(&repo, &third);
    // The fixture is what it claims to be.
    assert!(expected.trees.len() >= 16 && expected.blobs.len() >= 20, "{expected:?}");
    let listing = repo.ls_tree(&third);
    for mode in Mode::ALL {
        assert!(listing.iter().any(|l| l.mode == mode), "no entry of mode {mode:?}");
    }
    assert!(listing.iter().any(|l| std::str::from_utf8(&l.path).is_err()));

    // From the work tree's repository on one thread and on several, and
    // from a bare clone: the same store content and the same counters.
    let bare = repo.beside("bare.git");
    repo.git(&["clone", "--quiet", "--bare", ".", bare.to_str().unwrap()], b"");
    let mut all_stats: Vec<IngestStats> = Vec::new();
    for (name, path, threads) in [
        ("one-thread", repo.path(), 1),
        ("four-threads", repo.git_dir(), 4),
        ("bare", bare.clone(), 2),
    ] {
        let source = SourceRepo::open(&path).unwrap();
        assert_eq!(source.commit(&third).unwrap().tree, repo.tree_of(&third));
        let store = open(&repo, name);
        // Small blob batches, so that the blobs span several segments.
        let options = IngestOptions { blob_batch_bytes: 100_000, ..options(threads) };
        let stats = Ingester::new(&source, &store, options).ingest_commit(&third).unwrap();
        assert_store_equals_git(&store, &repo, &third);
        assert_reads_equal(&stats, &expected, name);
        assert_eq!((stats.commits, stats.commits_present), (1, 0));
        assert!(store.blobs().stats().segments >= 4, "{:?}", store.blobs().stats());
        // Everything in the stores hashes to its id.
        assert_eq!(store.trees().snapshot().verify().unwrap(), expected.trees.len() as u64);
        assert_eq!(store.blobs().snapshot().verify(2).unwrap(), expected.blobs.len() as u64);
        // The parents were not asked for and are not there.
        assert!(!store.trees().contains(&repo.tree_of(&first)));
        all_stats.push(IngestStats { elapsed: Default::default(), ..stats });
    }
    assert!(all_stats.iter().all(|stats| *stats == all_stats[0]), "{all_stats:#?}");
    assert_eq!(repo.fingerprint(), before, "ingest wrote to its source");
}

#[test]
fn the_comparison_with_git_finds_differences() {
    // The checker must fail when the store is not the commit: compare a
    // store that holds one commit with another commit, and a store that
    // shows pointers with the expectation of resolved content.
    let repo = Repo::init("checker");
    let commits = repo.commit_all(&[
        vec![write("a.txt", "one\n"), write("dir/b.txt", "two\n")],
        vec![write("a.txt", "changed\n"), write("dir/c.txt", "three\n")],
    ]);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = open(&repo, "store");
    Ingester::new(&source, &store, options(1)).ingest_commit(&commits[0]).unwrap();
    assert_store_equals_git(&store, &repo, &commits[0]);

    let differences = compare_with_git(&store, &repo, &commits[1], &Resolved::new());
    let text = differences.join("\n");
    assert!(text.contains("\"a.txt\": not found") || text.contains("tree \"\":"), "{text}");
    assert!(text.contains("\"dir/c.txt\": not found"), "{text}");

    let blob = repo.oid(&["rev-parse", &format!("{}:a.txt", commits[0])], b"");
    let sha256 =
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".parse().unwrap();
    let resolved = Resolved::from([(blob, (sha256, b"abc".to_vec()))]);
    let text = compare_with_git(&store, &repo, &commits[0], &resolved).join("\n");
    assert!(text.contains("\"a.txt\": LFS id None"), "{text}");
    assert!(text.contains("\"a.txt\": size 4, expected 3"), "{text}");
}

#[test]
fn ingesting_twice_is_a_no_op() {
    let repo = Repo::init("twice");
    let commit = repo.commit(varied_tree());
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = open(&repo, "store");
    let mut ingester = Ingester::new(&source, &store, options(3));
    let first = ingester.ingest_commit(&commit).unwrap();
    assert!(first.trees_inserted > 0 && first.blobs_inserted > 0);
    let files = store_files(&repo.beside("store"));

    // The second time only the commit object is read: nothing is new.
    let second = ingester.ingest_commit(&commit).unwrap();
    let nothing = IngestStats { commits: 1, commits_present: 1, ..IngestStats::default() };
    assert_eq!(IngestStats { elapsed: Default::default(), ..second }, nothing);
    assert_eq!(store_files(&repo.beside("store")), files, "a no-op wrote to the store");
    assert_store_equals_git(&store, &repo, &commit);

    // Also from a new process' point of view: reopen and ingest again.
    drop(ingester);
    let store = without_children(|| {
        drop(store);
        open(&repo, "store")
    });
    let third = Ingester::new(&source, &store, options(1)).ingest_commit(&commit).unwrap();
    assert_eq!(IngestStats { elapsed: Default::default(), ..third }, nothing);
    assert_eq!(store_files(&repo.beside("store")), files);
}

#[test]
fn a_child_after_its_parent_reads_only_the_diff() {
    let repo = Repo::init("diff");
    // A wide directory three levels down: 300 files beside the one that
    // changes, which must cost nothing.
    let mut base = varied_tree();
    for i in 0..300 {
        base.push(write(format!("wide/in/here/f{i:03}.txt"), content(100 + i, 200)));
    }
    let commits = repo.commit_all(&[
        base,
        // One file changes: its blob and the four trees above it.
        vec![write("wide/in/here/f007.txt", "changed\n")],
        // A file moves: new trees, and no new blob.
        vec![delete("d0"), write("moved/d0", "sorts after d/\n")],
        // Only a mode changes: new trees, no new blob.
        vec![write_mode("README.md", 0o100_755, "# fixture\n")],
        // A deletion: one new tree (the root), nothing else.
        vec![delete("upper")],
        // New content at two paths at once: one blob.
        vec![write("twice/a", "new twice\n"), write("twice/b/c", "new twice\n")],
        // Content that an earlier commit had and a later one removed.
        vec![write("upper", "case differs too\n")],
        // A file becomes a directory and a directory a file.
        vec![
            delete("README.md"),
            write("README.md/part", "now a directory\n"),
            delete("dup"),
            write("dup", "now a file\n"),
        ],
        // Nothing changes at all: the same tree as its parent.
        vec![],
    ]);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = open(&repo, "store");
    let mut ingester = Ingester::new(&source, &store, options(2));

    let mut held = Closure::default();
    let mut read = Vec::new();
    for (index, commit) in commits.iter().enumerate() {
        let closure = Closure::of(&repo, commit);
        let new = closure.minus(&held);
        let stats = ingester.ingest_commit(commit).unwrap();
        assert_reads_equal(&stats, &new, &format!("commit {index}"));
        assert_store_equals_git(&store, &repo, commit);
        read.push((stats.trees_read, stats.blobs_read));
        held.extend(&closure);
    }
    // The numbers the comments above promise, spelled out.
    assert_eq!(read[1], (4, 1), "one file three directories down");
    assert_eq!(read[2], (2, 0), "a move");
    assert_eq!(read[3], (1, 0), "a mode change");
    assert_eq!(read[4], (1, 0), "a deletion");
    assert_eq!(read[5], (3, 1), "one blob at two new paths");
    assert_eq!(read[6], (1, 0), "content the store has from an older commit");
    assert_eq!(read[8], (0, 0), "an empty commit");
    // Every earlier commit is still complete.
    for commit in &commits {
        assert_store_equals_git(&store, &repo, commit);
    }

    // Out of order works too, and costs the difference to what is held:
    // a fresh store given the last commit first, then the first.
    let store = open(&repo, "backwards");
    let mut ingester = Ingester::new(&source, &store, options(2));
    let last = Closure::of(&repo, &commits[8]);
    assert_reads_equal(&ingester.ingest_commit(&commits[8]).unwrap(), &last, "last first");
    let first = Closure::of(&repo, &commits[0]).minus(&last);
    assert_reads_equal(&ingester.ingest_commit(&commits[0]).unwrap(), &first, "then the first");
    assert_store_equals_git(&store, &repo, &commits[0]);
    assert_store_equals_git(&store, &repo, &commits[8]);
}

#[test]
fn trees_git_writes_in_unusual_ways() {
    let repo = Repo::init("odd-trees");
    let blob = repo.oid(&["hash-object", "-w", "--stdin"], b"group writable\n");
    let empty_tree = repo.oid(&["hash-object", "-w", "-t", "tree", "--stdin"], b"");
    assert_eq!(empty_tree.to_string(), "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
    // Git of long ago wrote 100664 for a group-writable file; stock git
    // still reads such a tree, as 100644. An empty directory cannot be
    // committed from a work tree, and a tree can still hold one.
    let listing = format!(
        "100664 blob {blob}\told-mode\n040000 tree {empty_tree}\tempty-dir\n100644 blob {blob}\tplain\n"
    );
    let tree = repo.oid(&["mktree"], listing.as_bytes());
    let commit = repo.oid(&["commit-tree", "-m", "odd", &tree.to_string()], b"");
    // The root tree of a commit can be the empty tree as well.
    let empty_commit = repo.oid(&["commit-tree", "-m", "empty", &empty_tree.to_string()], b"");

    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = open(&repo, "store");
    let mut ingester = Ingester::new(&source, &store, options(1));
    let stats = ingester.ingest_commit(&commit).unwrap();
    assert_eq!((stats.trees_read, stats.blobs_read), (2, 1));
    assert_store_equals_git(&store, &repo, &commit);
    let trees = store.trees().snapshot();
    assert_eq!(trees.lookup(&tree, b"old-mode").unwrap().unwrap().mode(), Mode::Regular);
    assert_eq!(trees.get(&empty_tree).unwrap().len(), 0);
    // The record reproduces the tree object, old mode included.
    let mut body = Vec::new();
    trees.get(&tree).unwrap().write_git_tree(&mut body).unwrap();
    assert_eq!(body, repo.git(&["cat-file", "tree", &tree.to_string()], b""));
    drop(trees);

    let stats = ingester.ingest_commit(&empty_commit).unwrap();
    assert_eq!((stats.commits_present, stats.objects_read()), (1, 0), "the empty tree is held");
    assert_store_equals_git(&store, &repo, &empty_commit);
}

/// A commit is read by its id: its root tree and first parent are
/// git's. (Names are the caller's to resolve; `SourceRepo::resolve` and
/// its test of `git rev-parse` went with the binary that used them.)
#[test]
fn commits_are_read_as_git_has_them() {
    let repo = Repo::init("revisions");
    let commits = repo.commit_all(&[
        vec![write("a", "1\n")],
        vec![write("a", "2\n")],
        vec![write("a", "3\n")],
    ]);
    let source = SourceRepo::open(&repo.path()).unwrap();
    for (rev, expected) in [("HEAD", commits[2]), ("HEAD~2", commits[0]), ("main^", commits[1])] {
        let info = source.commit(&repo.rev(rev)).unwrap();
        assert_eq!(info.commit, expected, "{rev}");
        assert_eq!(info.tree, repo.tree_of(&expected), "{rev}");
    }
    assert_eq!(source.commit(&commits[1]).unwrap().first_parent, Some(commits[0]));
    assert_eq!(source.commit(&commits[0]).unwrap().first_parent, None);

    let missing: Oid = "00000000000000000000000000000000000000aa".parse().unwrap();
    assert!(matches!(
        source.commit(&missing),
        Err(IngestError::ObjectMissing { oid, .. }) if oid == missing
    ));
    // A tree is not a commit.
    let tree = repo.tree_of(&commits[0]);
    assert!(matches!(source.commit(&tree), Err(IngestError::ObjectKindMismatch { .. })));
    // Not a repository at all.
    let nowhere = repo.beside("nowhere");
    std::fs::create_dir(&nowhere).unwrap();
    assert!(matches!(
        SourceRepo::open(&nowhere),
        Err(IngestError::OpenRepository { path, .. }) if path == nowhere
    ));
}

#[test]
fn a_store_keeps_its_policy_and_its_single_writer() {
    let repo = Repo::init("policy");
    let commit = repo.commit(vec![write("a", "1\n")]);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let root = repo.beside("store");
    let store = IngestStore::open(&root, LfsPolicy::Pointer).unwrap();
    assert_eq!(store.lfs(), &LfsPolicy::Pointer);

    // A second writer is refused by the stores' own lock.
    assert!(matches!(
        IngestStore::open(&root, LfsPolicy::Pointer),
        Err(IngestError::Store(StoreError::Locked { .. }))
    ));
    Ingester::new(&source, &store, options(1)).ingest_commit(&commit).unwrap();

    let resolve = LfsPolicy::Resolve { lfs_dir: repo.git_dir().join("lfs") };
    let marker = root.join("INGEST");
    let text = std::fs::read_to_string(&marker).unwrap();
    assert_eq!(text, "hr-ingest store 1\nlfs pointer\n");
    let store = without_children(|| {
        drop(store);
        // The other policy is refused, before and after reopening the same.
        for _ in 0..2 {
            match IngestStore::open(&root, resolve.clone()) {
                Err(IngestError::PolicyMismatch { path, stored, requested }) => {
                    assert_eq!(path, root);
                    assert_eq!((stored, requested), ("pointer", "resolve"));
                }
                other => panic!("expected a policy mismatch, got {other:?}"),
            }
            drop(IngestStore::open(&root, LfsPolicy::Pointer).unwrap());
        }

        // A marker this build does not understand, and data without one.
        std::fs::write(&marker, "hr-ingest store 9\nlfs pointer\n").unwrap();
        assert!(matches!(
            IngestStore::open(&root, LfsPolicy::Pointer),
            Err(IngestError::StoreMarker { reason: "unknown content", .. })
        ));
        std::fs::remove_file(&marker).unwrap();
        assert!(matches!(
            IngestStore::open(&root, LfsPolicy::Pointer),
            Err(IngestError::StoreMarker { path, .. }) if path == marker
        ));
        assert!(!marker.exists(), "a refused store is not given a marker");
        std::fs::write(&marker, &text).unwrap();
        IngestStore::open(&root, LfsPolicy::Pointer).unwrap()
    });
    assert_store_equals_git(&store, &repo, &commit);

    // An empty directory becomes a store under the policy asked for.
    let fresh = IngestStore::open(&repo.beside("fresh"), resolve.clone()).unwrap();
    assert_eq!(fresh.lfs(), &resolve);
    assert_eq!(
        std::fs::read_to_string(repo.beside("fresh").join("INGEST")).unwrap(),
        "hr-ingest store 1\nlfs resolve\n"
    );
}

/// A repository of the other object format is refused by name. Stock
/// git says what the format is.
#[test]
fn a_sha256_repository_is_refused_by_name() {
    let dir = common::TempDir::new("sha256");
    let path = dir.join("repo");
    std::fs::create_dir(&path).unwrap();
    common::git(&path, &["init", "--quiet", "--object-format=sha256", "."], b"");
    let said = common::git(&path, &["rev-parse", "--show-object-format"], b"");
    assert_eq!(said, b"sha256\n", "stock git");
    match SourceRepo::open(&path) {
        Err(IngestError::UnsupportedObjectFormat { path: named, format }) => {
            assert_eq!((named, format.as_str()), (path, "sha256"));
        }
        other => panic!("expected the object format to be refused, got {other:?}"),
    }
}

/// The two byte counters are the bytes the stores took: the frames of
/// the commit's blobs as the blob store holds them, and the records of
/// its trees as the tree store holds them.
#[test]
fn the_byte_counters_are_the_bytes_the_stores_hold() {
    let repo = Repo::init("byte-counters");
    let commit = repo.commit(varied_tree());
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = open(&repo, "store");
    let stats = Ingester::new(&source, &store, options(2)).ingest_commit(&commit).unwrap();
    let closure = Closure::of(&repo, &commit);
    let blobs = store.blobs().snapshot();
    let frames: u64 = closure
        .blobs
        .iter()
        .map(|oid| blobs.frame(&ContentId::Blob(*oid)).unwrap().as_bytes().len() as u64)
        .sum();
    assert!(frames > 0);
    assert_eq!(stats.stored_bytes, frames);
    let trees = store.trees().snapshot();
    let records: u64 =
        closure.trees.iter().map(|oid| trees.get(oid).unwrap().as_bytes().len() as u64).sum();
    assert!(records > 0);
    assert_eq!(stats.tree_record_bytes, records);
}

/// "Reads exactly what is new", shown without the crate's own counters:
/// the child is ingested from a repository that holds nothing but the
/// child's commit object and the objects stock git lists as new in it.
/// With one of them gone, the same ingest fails.
#[test]
fn a_child_is_ingested_from_a_source_that_holds_only_what_is_new() {
    let repo = Repo::init("thin");
    let parent = repo.commit(varied_tree());
    let child = repo.commit(vec![
        write("src/main.rs", content(21, 3000)),
        write("src/added/new.rs", content(22, 700)),
    ]);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let thin = repo.beside("thin.git");
    std::fs::create_dir(&thin).unwrap();
    common::git(&thin, &["init", "--quiet", "--bare", "."], b"");
    let range = format!("{parent}..{child}");
    let listed = repo.git(&["rev-list", "--objects", "--no-object-names", &range], b"");
    let new: Vec<String> = String::from_utf8(listed).unwrap().lines().map(str::to_owned).collect();
    let mut a_new_blob = None;
    for oid in &new {
        let kind = String::from_utf8(repo.git(&["cat-file", "-t", oid], b"")).unwrap();
        let kind = kind.trim();
        let body = repo.git(&["cat-file", kind, oid], b"");
        let copied = common::git_oid(&thin, &["hash-object", "-w", "-t", kind, "--stdin"], &body);
        assert_eq!(&copied.to_string(), oid);
        if kind == "blob" {
            a_new_blob = Some(copied);
        }
    }
    let new_in_child = Closure::of(&repo, &child).minus(&Closure::of(&repo, &parent));
    assert_eq!(new.len(), 1 + new_in_child.trees.len() + new_in_child.blobs.len());

    let thin_source = SourceRepo::open(&thin).unwrap();
    for name in ["thin-store", "control-store"] {
        let store = open(&repo, name);
        Ingester::new(&source, &store, options(1)).ingest_commit(&parent).unwrap();
        if name == "control-store" {
            // One object fewer, and the ingest cannot be done.
            let gone = a_new_blob.unwrap();
            let hex = gone.to_string();
            std::fs::remove_file(thin.join("objects").join(&hex[..2]).join(&hex[2..])).unwrap();
            let thin_source = SourceRepo::open(&thin).unwrap();
            match Ingester::new(&thin_source, &store, options(1)).ingest_commit(&child) {
                Err(IngestError::ObjectMissing { oid, .. }) => assert_eq!(oid, gone),
                other => panic!("expected a missing object, got {other:?}"),
            }
            assert!(!store.trees().contains(&repo.tree_of(&child)));
        } else {
            Ingester::new(&thin_source, &store, options(1)).ingest_commit(&child).unwrap();
            assert_store_equals_git(&store, &repo, &child);
        }
    }
}
