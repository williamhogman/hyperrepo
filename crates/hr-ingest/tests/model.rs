//! Property test: random histories, ingested in random order by random
//! calls, against a model built from stock git's own listings.
//!
//! The model is the set of objects the store holds: the union of the
//! object sets (`git ls-tree -r -t`) of every commit ingested so far. An
//! ingest call must read from the source exactly the objects of its
//! commits that the model does not hold, and afterwards the store must
//! answer for every path of those commits as git does.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::HashSet;

use hr_core::Oid;
use hr_ingest::{IngestOptions, IngestStore, Ingester, LfsPolicy, SourceRepo};
use proptest::prelude::*;

use common::{
    Change, Closure, Repo, assert_reads_equal, assert_store_equals_git, config, content, delete,
    options, write_mode,
};

/// Directories a step can touch: nested, wide apart, with a space, with
/// bytes that are no encoding, and two that differ only in case.
const DIRS: [&[u8]; 8] = [b"", b"a", b"a/b", b"a/b/c", b"x y", b"\xff\xfe", b"A", b"a/b/c/d/e"];
/// File names: none equals a directory name, two differ only in case, and
/// `f.txt` sorts on the other side of a directory `f` would.
const NAMES: [&[u8]; 6] = [b"f1", b"f2", b"F1", b"caf\xe9", b"z.rs", b"f.txt"];
/// Content lengths: empty, tiny, around the LFS pointer sizes, a few
/// kilobytes, and one large enough to be worth a second thread.
const LENGTHS: [usize; 9] = [0, 1, 40, 130, 700, 3000, 20_000, 70_000, 300_000];

fn path(dir: usize, name: usize) -> Vec<u8> {
    let mut path = DIRS[dir].to_vec();
    if !path.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(NAMES[name]);
    path
}

/// The bytes of content number `index`; few enough that the same content
/// often comes back at another path or in a later commit.
fn bytes(index: usize) -> Vec<u8> {
    let len = LENGTHS[index % LENGTHS.len()];
    if len == 0 { Vec::new() } else { content(index as u64, len) }
}

fn change() -> impl Strategy<Value = Change> {
    let place = (0..DIRS.len(), 0..NAMES.len());
    prop_oneof![
        6 => (place.clone(), 0..2 * LENGTHS.len(), any::<bool>()).prop_map(|((dir, name), index, exec)| {
            write_mode(path(dir, name), if exec { 0o100_755 } else { 0o100_644 }, bytes(index))
        }),
        1 => (place.clone(), 0..NAMES.len()).prop_map(|((dir, name), target)| {
            write_mode(path(dir, name), 0o120_000, NAMES[target])
        }),
        2 => place.prop_map(|(dir, name)| delete(path(dir, name))),
        1 => (1..DIRS.len()).prop_map(|dir| delete(DIRS[dir])),
    ]
}

/// One ingest call. The numbers pick commits: each is reduced to an
/// index into the history, or into the part of it before the range's end.
#[derive(Debug, Clone)]
enum Call {
    Commit(usize),
    Range { from: Option<usize>, to: usize },
}

fn call() -> impl Strategy<Value = (Call, usize, usize)> {
    let which = prop_oneof![
        any::<usize>().prop_map(Call::Commit),
        (proptest::option::of(any::<usize>()), any::<usize>())
            .prop_map(|(from, to)| Call::Range { from, to }),
    ];
    (which, prop::sample::select(vec![1usize, 2, 64]), prop::sample::select(vec![1usize, 3]))
}

proptest! {
    #![proptest_config(config(12))]

    #[test]
    fn ingest_reads_what_is_new_and_the_store_equals_git(
        history in proptest::collection::vec(proptest::collection::vec(change(), 1..5), 2..8),
        calls in proptest::collection::vec(call(), 1..5),
        empty_trees in proptest::collection::vec(0usize..3, 0..3),
    ) {
        let repo = Repo::init("model");
        let mut commits = repo.commit_all(&history);
        // Commits that use the empty tree, which git knows without an
        // object file: as a directory entry, nested, and as a root tree.
        // Git's index cannot hold an empty directory, so these are made
        // with plumbing on top of the generated history.
        for shape in empty_trees {
            let parent = commits[commits.len() - 1];
            commits.push(repo.commit_with_empty_tree(&parent, shape));
        }
        prop_assert_eq!(&repo.first_parents("main"), &commits);
        let closures: Vec<Closure> = commits.iter().map(|c| Closure::of(&repo, c)).collect();
        let source = SourceRepo::open(&repo.path()).unwrap();
        let store = IngestStore::open(&repo.beside("store"), LfsPolicy::Pointer).unwrap();

        let mut held = Closure::default();
        let mut complete: HashSet<Oid> = HashSet::new();
        // The last call takes the whole history, so that every commit is
        // checked at the end whatever the calls before it were.
        let whole = (Call::Range { from: None, to: commits.len() - 1 }, 2, 2);
        for (index, (call, batch, threads)) in calls.iter().chain([&whole]).enumerate() {
            // Small blob batches: the large content spans several.
            let options = IngestOptions {
                commits_per_batch: *batch,
                blob_batch_bytes: 50_000,
                ..options(*threads)
            };
            let mut ingester = Ingester::new(&source, &store, options);
            // The commits the call is about, oldest first.
            let (targets, stats) = match call {
                Call::Commit(at) => {
                    let at = at % commits.len();
                    (at..=at, ingester.ingest_commit(&commits[at]).unwrap())
                }
                Call::Range { from, to } => {
                    let to = to % commits.len();
                    // An exclusive start somewhere before the end.
                    let from = from.filter(|_| to > 0).map(|from| from % to);
                    let stats =
                        ingester.ingest_range(from.map(|from| &commits[from]), &commits[to]).unwrap();
                    (from.map_or(0, |from| from + 1)..=to, stats)
                }
            };
            let mut wanted = Closure::default();
            for at in targets.clone() {
                wanted.extend(&closures[at]);
            }
            let context = format!("call {index}: {call:?}, batches of {batch}, {threads} threads");
            assert_reads_equal(&stats, &wanted.minus(&held), &context);
            prop_assert_eq!(stats.commits, targets.clone().count() as u64, "{}", &context);
            // A commit counts as present if the store held its root tree
            // when its batch began, or an older commit of the batch has
            // that root tree. The store holds every tree of the batches
            // before it, subtrees included: a commit whose root is the
            // empty tree is present once an older batch stored an empty
            // directory.
            let mut roots = held.trees.clone();
            let mut present = 0u64;
            let in_order: Vec<usize> = targets.clone().collect();
            for batch_of in in_order.chunks(*batch) {
                for &at in batch_of {
                    if !roots.insert(repo.tree_of(&commits[at])) {
                        present += 1;
                    }
                }
                for &at in batch_of {
                    roots.extend(closures[at].trees.iter().copied());
                }
            }
            prop_assert_eq!(stats.commits_present, present, "{}", &context);
            held.extend(&wanted);
            for at in targets {
                if complete.insert(commits[at]) {
                    assert_store_equals_git(&store, &repo, &commits[at]);
                }
            }
        }
        // Nothing an earlier call stored was disturbed by a later one.
        prop_assert_eq!(complete.len(), commits.len());
        for commit in &commits {
            assert_store_equals_git(&store, &repo, commit);
        }
        let (trees, blobs) = (store.trees().snapshot(), store.blobs().snapshot());
        prop_assert_eq!(trees.verify().unwrap(), held.trees.len() as u64);
        prop_assert_eq!(blobs.verify(2).unwrap(), held.blobs.len() as u64);
    }
}
