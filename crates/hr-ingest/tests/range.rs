//! `ingest_range`: first-parent history, oldest first, in batches;
//! idempotent, resumable, and the same result whatever the batch size.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use hr_core::Oid;
use hr_ingest::{
    IngestError, IngestOptions, IngestStats, IngestStore, Ingester, LfsPolicy, SourceRepo,
};

use common::{
    Closure, Repo, assert_reads_equal, assert_store_equals_git, content, delete, options, write,
};

fn open(repo: &Repo, name: &str) -> IngestStore {
    IngestStore::open(&repo.beside(name), LfsPolicy::Pointer).unwrap()
}

fn without_time(stats: IngestStats) -> IngestStats {
    IngestStats { elapsed: Default::default(), ..stats }
}

/// Twelve commits on main, each touching a few files.
fn linear_history(repo: &Repo) -> Vec<Oid> {
    let mut commits = vec![
        (0..40).map(|i| write(format!("dir{}/file{i}.txt", i % 5), content(i, 400))).collect(),
    ];
    for step in 1..12u64 {
        let mut changes = vec![
            write(format!("dir{}/file{}.txt", step % 5, step), content(1000 + step, 300)),
            write(format!("new/in/step{step}.rs"), content(2000 + step, 900)),
        ];
        if step % 4 == 0 {
            changes.push(delete(format!("dir{}/file{}.txt", (step + 1) % 5, step + 1)));
        }
        commits.push(changes);
    }
    repo.commit_all(&commits)
}

#[test]
fn a_range_is_ingested_oldest_first_and_only_once() {
    let repo = Repo::init("range");
    let commits = linear_history(&repo);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let chain = source.first_parent_range(None, &commits[11]).unwrap();
    assert_eq!(chain.iter().map(|c| c.commit).collect::<Vec<_>>(), commits);
    assert_eq!(chain[0].first_parent, None);
    assert_eq!(chain[5].first_parent, Some(commits[4]));

    let mut everything = Closure::default();
    for commit in &commits {
        everything.extend(&Closure::of(&repo, commit));
    }

    // Whatever the batch size and the number of threads, the range reads
    // each object of the history once, and the store ends up the same.
    let mut seen = Vec::new();
    for (batch, threads) in [(1, 1), (5, 2), (64, 4)] {
        let store = open(&repo, &format!("batch-{batch}"));
        let options = IngestOptions { commits_per_batch: batch, ..options(threads) };
        let mut ingester = Ingester::new(&source, &store, options);
        let stats = ingester.ingest_range(None, &commits[11]).unwrap();
        assert_eq!((stats.commits, stats.commits_present), (12, 0));
        assert_reads_equal(&stats, &everything, &format!("batches of {batch}"));
        for commit in &commits {
            assert_store_equals_git(&store, &repo, commit);
        }
        seen.push(without_time(stats));

        // Again: every commit is found present, nothing is read.
        let again = ingester.ingest_range(None, &commits[11]).unwrap();
        let nothing = IngestStats { commits: 12, commits_present: 12, ..IngestStats::default() };
        assert_eq!(without_time(again), nothing);
    }
    assert!(seen.iter().all(|stats| *stats == seen[0]), "{seen:#?}");
}

#[test]
fn commits_with_equal_trees_count_alike_whatever_the_batch_size() {
    // Found by the property test in `model.rs`: a commit with the tree of
    // an older commit of the same range was counted as present only when
    // a batch boundary lay between the two.
    let repo = Repo::init("equal-trees");
    let commits = repo.commit_all(&[
        vec![write("a", "a\n")],
        vec![],
        vec![write("b", "b\n")],
        vec![delete("b")],
    ]);
    assert_eq!(repo.tree_of(&commits[0]), repo.tree_of(&commits[1]));
    assert_eq!(repo.tree_of(&commits[0]), repo.tree_of(&commits[3]));
    let source = SourceRepo::open(&repo.path()).unwrap();
    for batch in [1, 2, 3, 64] {
        let store = open(&repo, &format!("batch-{batch}"));
        let options = IngestOptions { commits_per_batch: batch, ..options(1) };
        let stats =
            Ingester::new(&source, &store, options).ingest_range(None, &commits[3]).unwrap();
        assert_eq!((stats.commits, stats.commits_present), (4, 2), "batches of {batch}");
        assert_eq!((stats.trees_read, stats.blobs_read), (2, 2), "batches of {batch}");
    }
}

#[test]
fn a_range_starts_after_its_exclusive_end_and_resumes() {
    let repo = Repo::init("resume");
    let commits = linear_history(&repo);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = open(&repo, "store");
    let mut ingester = Ingester::new(&source, &store, options(2));

    // (commits[7], commits[9]] is two commits, and nothing older.
    let stats = ingester.ingest_range(Some(&commits[7]), &commits[9]).unwrap();
    assert_eq!((stats.commits, stats.commits_present), (2, 0));
    let mut held = Closure::of(&repo, &commits[8]);
    held.extend(&Closure::of(&repo, &commits[9]));
    assert_reads_equal(&stats, &held, "two commits into an empty store");
    for (index, commit) in commits.iter().enumerate() {
        let present = store.trees().contains(&repo.tree_of(commit));
        assert_eq!(present, index == 8 || index == 9, "commit {index}");
    }
    assert_eq!(
        source
            .first_parent_range(Some(&commits[7]), &commits[9])
            .unwrap()
            .iter()
            .map(|c| c.commit)
            .collect::<Vec<_>>(),
        [commits[8], commits[9]]
    );

    // The whole history afterwards costs what the first call left.
    let stats = ingester.ingest_range(None, &commits[11]).unwrap();
    assert_eq!((stats.commits, stats.commits_present), (12, 2));
    let mut everything = Closure::default();
    for commit in &commits {
        everything.extend(&Closure::of(&repo, commit));
    }
    assert_reads_equal(&stats, &everything.minus(&held), "the rest of the history");
    for commit in &commits {
        assert_store_equals_git(&store, &repo, commit);
    }

    // An empty range, and a start that is not on the chain.
    let empty = ingester.ingest_range(Some(&commits[3]), &commits[3]).unwrap();
    assert_eq!(without_time(empty), IngestStats::default());
    match ingester.ingest_range(Some(&commits[9]), &commits[4]) {
        Err(IngestError::NotFirstParentAncestor { from, to }) => {
            assert_eq!((from, to), (commits[9], commits[4]));
        }
        other => panic!("expected a range error, got {other:?}"),
    }
}

#[test]
fn a_range_follows_first_parents_only() {
    let repo = Repo::init("merge");
    let base = repo.commit(vec![write("a.txt", "base\n"), write("dir/b.txt", "base\n")]);
    // A side branch with two commits, merged into main after main moved.
    repo.git(&["branch", "side", &base.to_string()], b"");
    let main1 = repo.commit(vec![write("a.txt", "main\n")]);
    // The base tree with one more file, built without a work tree.
    let side_tree = |content: &str, name: &str| {
        let blob = repo.oid(&["hash-object", "-w", "--stdin"], content.as_bytes());
        let base_tree = repo.tree_of(&base).to_string();
        let listing = String::from_utf8(repo.git(&["ls-tree", &base_tree], b"")).unwrap();
        let listing = format!("{listing}100644 blob {blob}\t{name}\n");
        repo.oid(&["mktree"], listing.as_bytes())
    };
    let side1_tree = side_tree("side one\n", "side1.txt");
    let side1 = repo.oid(
        &["commit-tree", "-m", "side 1", "-p", &base.to_string(), &side1_tree.to_string()],
        b"",
    );
    let side2_tree = side_tree("side two\n", "side2.txt");
    let side2 = repo.oid(
        &["commit-tree", "-m", "side 2", "-p", &side1.to_string(), &side2_tree.to_string()],
        b"",
    );
    // The merge keeps main's a.txt and takes side2.txt.
    let merged_listing = {
        let main_listing =
            String::from_utf8(repo.git(&["ls-tree", &repo.tree_of(&main1).to_string()], b""))
                .unwrap();
        let blob = repo.oid(&["hash-object", "-w", "--stdin"], b"side two\n");
        format!("{main_listing}100644 blob {blob}\tside2.txt\n")
    };
    let merged_tree = repo.oid(&["mktree"], merged_listing.as_bytes());
    let merge = repo.oid(
        &[
            "commit-tree",
            "-m",
            "merge",
            "-p",
            &main1.to_string(),
            "-p",
            &side2.to_string(),
            &merged_tree.to_string(),
        ],
        b"",
    );
    repo.git(&["update-ref", "refs/heads/main", &merge.to_string()], b"");
    let tip = repo.commit(vec![write("dir/c.txt", "after the merge\n")]);
    assert_eq!(repo.first_parents("main"), [base, main1, merge, tip]);

    let source = SourceRepo::open(&repo.path()).unwrap();
    assert_eq!(source.commit(&merge).unwrap().first_parent, Some(main1));
    let store = open(&repo, "store");
    let stats = Ingester::new(&source, &store, options(1)).ingest_range(None, &tip).unwrap();
    assert_eq!(stats.commits, 4);
    for commit in [base, main1, merge, tip] {
        assert_store_equals_git(&store, &repo, &commit);
    }
    // The side branch's own trees were never asked for.
    assert!(!store.trees().contains(&side1_tree));
    assert!(!store.trees().contains(&side2_tree));
    let mut expected = Closure::default();
    for commit in [base, main1, merge, tip] {
        expected.extend(&Closure::of(&repo, &commit));
    }
    assert_reads_equal(&stats, &expected, "first parents only");
}

#[test]
fn a_failure_in_a_range_keeps_every_older_commit() {
    let repo = Repo::init("range-failure");
    let commits = linear_history(&repo);
    repo.loosen();
    // A blob that only commit 6 brings in is removed from the source.
    let victim = repo.oid(&["rev-parse", &format!("{}:new/in/step6.rs", commits[6])], b"");
    let loose = repo.loose_path(&victim);
    let saved = repo.beside("saved-object");
    std::fs::rename(&loose, &saved).unwrap();

    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = open(&repo, "store");
    // One batch holds the whole range, so the failure is first met with
    // commits 0 to 11 in hand.
    let options = IngestOptions { commits_per_batch: 64, ..options(2) };
    let mut ingester = Ingester::new(&source, &store, options);
    match ingester.ingest_range(None, &commits[11]) {
        Err(IngestError::ObjectMissing { oid, location: Some(location), .. }) => {
            assert_eq!(oid, victim);
            assert_eq!(location.commit, commits[6], "the error names the commit it belongs to");
            assert_eq!(location.path, b"new/in/step6.rs");
            assert_eq!(location.to_string(), format!("{}:new/in/step6.rs", commits[6]));
        }
        other => panic!("expected a missing object, got {other:?}"),
    }
    for (index, commit) in commits.iter().enumerate() {
        let present = store.trees().contains(&repo.tree_of(commit));
        assert_eq!(present, index < 6, "commit {index}");
        if present {
            assert_store_equals_git(&store, &repo, commit);
        }
    }

    // With the object back, the same call finishes the range.
    std::fs::rename(&saved, &loose).unwrap();
    let source = SourceRepo::open(&repo.path()).unwrap();
    let mut ingester = Ingester::new(&source, &store, options);
    let stats = ingester.ingest_range(None, &commits[11]).unwrap();
    assert_eq!((stats.commits, stats.commits_present), (12, 6));
    for commit in &commits {
        assert_store_equals_git(&store, &repo, commit);
    }
}
