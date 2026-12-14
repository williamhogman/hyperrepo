//! The native writer against `git read-tree`: for commits of several
//! shapes the native index must be the very bytes stock git writes.
//!
//! This is the check R-ENG-GIT-OWNS-GIT-STATE demands of code that
//! produces a file git reads. The tree walk fed to the writer comes from
//! `git ls-tree`, so the test shares no tree model with the writer.
//!
//! The writer writes version 4 without an end-of-index-entries extension,
//! with either trailer. Stock git can write more into a live worktree
//! (version 2, that extension), and the reader must read it: every commit
//! is also read back from git's own file in those configurations.

// Test helpers outside `#[test]` functions may unwrap too: any failure here
// is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;

use hr_core::{Mode, Oid};
use hr_index::{Checksum, Index, Tail, Trailer, Version, ZERO_STAT};
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use common::{
    Repo, TreeItem, assert_same_bytes, cache_tree_of, entries_of, proptest_config, rewrite,
    write_native,
};

/// A commit id for gitlink entries. Git never looks the commit up.
const SOME_COMMIT: &str = "1111111111111111111111111111111111111111";

/// One configuration of stock git, and what its index then is.
#[derive(Debug, Clone)]
struct Configuration {
    settings: Vec<&'static str>,
    version: Version,
    trailer: Trailer,
    end_of_index_entries: bool,
}

impl Configuration {
    /// True if the native writer writes this format: its bytes are then
    /// compared with git's. Otherwise only the reader is.
    fn is_written(&self) -> bool {
        self.version == Version::V4 && !self.end_of_index_entries
    }
}

/// Every configuration compared: version 4 and version 2, each with the
/// SHA-1 trailer and with `index.skipHash`, and each with and without the
/// end-of-index-entries extension. The writer writes two of the eight.
fn configurations() -> Vec<Configuration> {
    let mut out = Vec::new();
    for (version_setting, version) in
        [("index.version=4", Version::V4), ("index.version=2", Version::V2)]
    {
        for (hash_setting, trailer) in
            [("index.skipHash=true", Trailer::Zero), ("index.skipHash=false", Trailer::Sha1)]
        {
            for end_of_index_entries in [false, true] {
                let mut settings = vec![version_setting, hash_setting];
                if end_of_index_entries {
                    settings.push("index.recordEndOfIndexEntries=true");
                }
                out.push(Configuration { settings, version, trailer, end_of_index_entries });
            }
        }
    }
    assert_eq!(out.iter().filter(|configuration| configuration.is_written()).count(), 2);
    out
}

/// What the reader must find in the index stock git wrote for a listing
/// in `configuration`: the format, every file of the listing in order
/// with zero stat words, and a valid cache-tree record for every tree.
fn check_reader(
    index: &Index<'_>,
    configuration: &Configuration,
    items: &[TreeItem],
    root: &Oid,
    label: &str,
) {
    let files = items.iter().filter(|item| item.mode != Mode::Tree).count();
    assert_eq!(index.version(), configuration.version, "{label}");
    assert_eq!(index.entry_count() as usize, files, "{label}");
    let expected_checksum = match configuration.trailer {
        Trailer::Sha1 => Checksum::Sha1,
        Trailer::Zero => Checksum::Skipped,
    };
    assert_eq!(index.checksum(), expected_checksum, "{label}");
    assert_eq!(index.has_end_of_index_entries(), configuration.end_of_index_entries, "{label}");
    index.check_cache_tree().unwrap_or_else(|error| panic!("{label}: {error}"));

    // Field for field: every entry is the listing's file, in order.
    let entries = entries_of(index);
    assert_eq!(entries.len(), files, "{label}");
    let listed = items.iter().filter(|item| item.mode != Mode::Tree);
    for (entry, item) in entries.iter().zip(listed) {
        assert_eq!(
            (&entry.path, entry.mode, entry.oid, entry.stat, entry.flags),
            (&item.path, item.mode, item.oid, ZERO_STAT, hr_index::EntryFlags::default()),
            "{label}"
        );
    }
    // Every tree of the commit has a valid record with its id.
    let trees: BTreeMap<Vec<u8>, Oid> =
        cache_tree_of(index).into_iter().map(|(path, tree)| (path, tree.unwrap().1)).collect();
    let mut listed_trees: BTreeMap<Vec<u8>, Oid> = items
        .iter()
        .filter(|item| item.mode == Mode::Tree)
        .map(|item| (item.path.clone(), item.oid))
        .collect();
    listed_trees.insert(Vec::new(), *root);
    assert_eq!(trees, listed_trees, "{label}");
}

/// Compares the native index for `commit` with stock git's in the
/// configurations the writer writes, checks in every configuration that
/// the reader finds the commit in git's file, and that writing again what
/// it found reproduces the file where the writer can.
fn check_commit(repo: &Repo, commit: &Oid, what: &str) {
    let items = repo.ls_tree(commit);
    let root = repo.root_tree(commit);
    for configuration in configurations() {
        let label = format!("{what} with {:?}", configuration.settings);
        let git = repo.read_tree(commit, &configuration.settings);
        if configuration.is_written() {
            let tail = Tail::plain(configuration.trailer);
            let native = write_native(&root, &items, |_| ZERO_STAT, &tail);
            assert_same_bytes(&native, &git, &label);
        }

        let index = Index::parse(&git).unwrap_or_else(|error| panic!("{label}: {error}"));
        check_reader(&index, &configuration, &items, &root, &label);

        // An empty tree inside a commit has a record and no entries, so
        // the entries alone cannot rebuild its record: skip those.
        if configuration.is_written()
            && !items.iter().any(|item| item.oid.to_string() == EMPTY_TREE)
        {
            assert_same_bytes(&rewrite(&index), &git, &format!("rewrite of {label}"));
        }
    }
}

const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

fn regular(repo: &Repo, paths: &[&[u8]]) -> Vec<(Mode, Oid, Vec<u8>)> {
    let blob = repo.blob(b"content\n");
    paths.iter().map(|path| (Mode::Regular, blob, path.to_vec())).collect()
}

#[test]
fn no_files() {
    let repo = Repo::init("empty");
    let commit = repo.commit(&[]);
    assert_eq!(repo.root_tree(&commit).to_string(), EMPTY_TREE);
    check_commit(&repo, &commit, "a commit with no files");
}

#[test]
fn one_file() {
    let repo = Repo::init("one");
    let commit = repo.commit(&regular(&repo, &[b"README.md"]));
    check_commit(&repo, &commit, "a commit with one file");
}

#[test]
fn deep_paths() {
    let repo = Repo::init("deep");
    let mut paths: Vec<Vec<u8>> = Vec::new();
    let mut dir = Vec::new();
    for depth in 0..40 {
        dir.extend_from_slice(format!("level-{depth}/").as_bytes());
        paths.push([dir.as_slice(), b"file.txt"].concat());
        if depth % 7 == 0 {
            paths.push([dir.as_slice(), b"another"].concat());
        }
    }
    let paths: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
    let commit = repo.commit(&regular(&repo, &paths));
    check_commit(&repo, &commit, "a chain of 40 nested directories");
}

#[test]
fn long_shared_prefixes_and_long_paths() {
    let repo = Repo::init("prefix");
    let mut paths: Vec<Vec<u8>> = Vec::new();
    // Many names that differ only at the very end, so that the version 4
    // "bytes to cut" value takes one and two varint bytes.
    let stem = "packages/a-rather-long-shared-prefix/".to_owned() + &"x".repeat(180);
    for number in 0..300 {
        paths.push(format!("{stem}-{number:03}.ts").into_bytes());
    }
    // Paths at and beyond 4095 bytes, where the length bits of the flags
    // word saturate: 4094, 4095, 4096 and 9000 bytes.
    for length in [4094usize, 4095, 4096, 9000] {
        let mut path = format!("long-{length}/").into_bytes();
        while path.len() < length {
            let room = (length - path.len()).min(200);
            path.extend(std::iter::repeat_n(b'p', room - 1));
            path.push(if path.len() + 1 < length { b'/' } else { b'q' });
        }
        assert_eq!(path.len(), length);
        paths.push(path);
    }
    let paths: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
    let commit = repo.commit(&regular(&repo, &paths));
    check_commit(&repo, &commit, "long shared prefixes and paths beyond 4095 bytes");
}

/// Names for which git's two orders disagree: in a tree a directory
/// sorts as if its name ended in `/`, in the index paths sort as plain
/// bytes, and the cache-tree orders subtrees by length first.
#[test]
fn names_that_sort_differently_in_tree_and_index_order() {
    let repo = Repo::init("order");
    let paths: [&[u8]; 19] = [
        b"foo",
        b"foo-bar/x",
        b"foo.txt",
        b"foo0",
        b"foo.d/y",
        b"bar/z",
        b"bar.c",
        b"bar-/w",
        b"a/1",
        b"aa/1",
        b"aaa/1",
        b"b/1",
        b"ab/1",
        b"B/1",
        b"sub/b/1",
        b"sub/aa/1",
        b"sub/a/1",
        b"sub/a.b/1",
        b"sub/a-b",
    ];
    let commit = repo.commit(&regular(&repo, &paths));
    check_commit(&repo, &commit, "names whose tree order and index order differ");
}

#[test]
fn executables_symlinks_and_gitlinks() {
    let repo = Repo::init("modes");
    let script = repo.blob(b"#!/bin/sh\n");
    let target = repo.blob(b"bin/run");
    let text = repo.blob(b"text\n");
    let submodule: Oid = SOME_COMMIT.parse().unwrap();
    let commit = repo.commit(&[
        (Mode::Executable, script, b"bin/run".to_vec()),
        (Mode::Symlink, target, b"link".to_vec()),
        (Mode::Regular, text, b"docs/readme".to_vec()),
        (Mode::Gitlink, submodule, b"vendor/lib".to_vec()),
        (Mode::Symlink, target, b"docs/link".to_vec()),
    ]);
    check_commit(&repo, &commit, "executable, symlink and gitlink entries");
}

#[test]
fn names_with_unusual_bytes() {
    let repo = Repo::init("bytes");
    let paths: [&[u8]; 8] = [
        b"with space/and\ttab",
        b"new\nline",
        b"\xff\xfe/\x80",
        b"\x01",
        b"caf\xc3\xa9/CAF\xc3\x89",
        b"Case/file",
        b"case/file",
        b"-dash/--double",
    ];
    let commit = repo.commit(&regular(&repo, &paths));
    check_commit(&repo, &commit, "names with control bytes and bytes that are not UTF-8");
}

/// A tree object may hold an empty tree. `git read-tree` gives it a
/// cache-tree record with zero entries, and so does the writer.
#[test]
fn an_empty_tree_inside_a_commit() {
    let repo = Repo::init("emptytree");
    let blob = repo.blob(b"content\n");
    let listing = format!("040000 tree {EMPTY_TREE}\tempty\n100644 blob {blob}\tfile\n");
    let inner = repo.git_text(&["mktree"], listing.as_bytes());
    let listing = format!("040000 tree {inner}\tdir\n040000 tree {EMPTY_TREE}\tzz\n");
    let outer = repo.git_text(&["mktree"], listing.as_bytes());
    let commit = repo.commit_tree(&outer);
    check_commit(&repo, &commit, "a commit that holds empty trees");
}

#[test]
fn twenty_thousand_files() {
    let repo = Repo::init("many");
    let blobs: Vec<Oid> = (0..7).map(|i| repo.blob(format!("blob {i}\n").as_bytes())).collect();
    let mut files = Vec::new();
    for number in 0..20_000u32 {
        // 40 packages of 20 directories of 25 files, with a mode mix.
        let path = format!(
            "packages/pkg-{:02}/src/module-{:02}/file-{number:05}.ts",
            number % 40,
            (number / 40) % 20
        );
        let mode = if number % 97 == 0 { Mode::Executable } else { Mode::Regular };
        files.push((mode, blobs[number as usize % blobs.len()], path.into_bytes()));
    }
    let commit = repo.commit(&files);
    assert_eq!(repo.ls_tree(&commit).iter().filter(|item| item.mode != Mode::Tree).count(), 20_000);
    check_commit(&repo, &commit, "a commit with 20,000 files");
}

/// A random set of files: (mode, path). Names are short and drawn from
/// few bytes, so shared prefixes, file and directory names that differ in
/// one byte, and names around `/` in byte order are common.
fn random_files() -> impl Strategy<Value = BTreeMap<Vec<u8>, Mode>> {
    let byte = proptest::sample::select(b"ab.-0 A\xff\x01".to_vec());
    let name = proptest::collection::vec(byte, 1..4).prop_map(|mut name| {
        if name == b"." || name == b".." {
            name.push(b'd');
        }
        name
    });
    let path = proptest::collection::vec(name, 1..5).prop_map(|names| names.join(&b'/'));
    let mode = proptest::sample::select(vec![
        Mode::Regular,
        Mode::Regular,
        Mode::Executable,
        Mode::Symlink,
        Mode::Gitlink,
    ]);
    proptest::collection::btree_map(path, mode, 0..40).prop_map(|files| {
        // A path cannot be both a file and a directory: drop every file
        // that is a directory of a later path.
        let paths: Vec<Vec<u8>> = files.keys().cloned().collect();
        files
            .into_iter()
            .filter(|(path, _)| {
                !paths.iter().any(|other| {
                    hr_core::path::strip_dir(other, path).is_some_and(|rest| !rest.is_empty())
                })
            })
            .collect()
    })
}

/// Random trees: the property behind the fixtures above.
#[test]
fn random_trees_match_git() {
    let repo = Repo::init("random");
    let blob = repo.blob(b"content\n");
    let submodule: Oid = SOME_COMMIT.parse().unwrap();
    let mut runner = TestRunner::new(proptest_config(24));
    runner
        .run(&random_files(), |files| {
            let files: Vec<(Mode, Oid, Vec<u8>)> = files
                .into_iter()
                .map(|(path, mode)| {
                    (mode, if mode == Mode::Gitlink { submodule } else { blob }, path)
                })
                .collect();
            let commit = repo.commit(&files);
            let items = repo.ls_tree(&commit);
            let root = repo.root_tree(&commit);
            // The writer's format with each trailer, and git's default
            // format for the reader alone.
            for (settings, version, trailer) in [
                (["index.version=4", "index.skipHash=true"], Version::V4, Trailer::Zero),
                (["index.version=4", "index.skipHash=false"], Version::V4, Trailer::Sha1),
                (["index.version=2", "index.skipHash=false"], Version::V2, Trailer::Sha1),
            ] {
                let configuration = Configuration {
                    settings: settings.to_vec(),
                    version,
                    trailer,
                    end_of_index_entries: false,
                };
                let git = repo.read_tree(&commit, &settings);
                let index = Index::parse(&git).map_err(|e| TestCaseError::fail(e.to_string()))?;
                check_reader(&index, &configuration, &items, &root, &format!("{settings:?}"));
                if configuration.is_written() {
                    let native = write_native(&root, &items, |_| ZERO_STAT, &Tail::plain(trailer));
                    if native != git {
                        return Err(TestCaseError::fail(format!(
                            "{settings:?}: {}",
                            common::first_difference(&native, &git)
                        )));
                    }
                    prop_assert_eq!(rewrite(&index), git);
                }
            }
            Ok(())
        })
        .unwrap();
}

/// What stock git writes by default, pinned so that a git upgrade that
/// changes it fails here first: no end-of-index-entries extension unless
/// asked for, and a cache-tree as the only extension.
#[test]
fn default_extensions_of_stock_git() {
    let repo = Repo::init("defaults");
    let commit = repo.commit(&regular(&repo, &[b"a", b"d/b"]));
    let signatures = |settings: &[&str]| -> Vec<String> {
        let bytes = repo.read_tree(&commit, settings);
        Index::parse(&bytes)
            .unwrap()
            .extensions()
            .map(|extension| String::from_utf8_lossy(&extension.signature).into_owned())
            .collect()
    };
    assert_eq!(signatures(&[]), ["TREE"]);
    assert_eq!(signatures(&["index.version=4", "index.skipHash=true"]), ["TREE"]);
    assert_eq!(signatures(&["index.recordEndOfIndexEntries=true"]), ["TREE", "EOIE"]);
    // Threaded reads add the entry offset table, which the reader checks
    // against the entries and the writer never produces.
    assert_eq!(signatures(&["index.threads=2"]), ["IEOT", "TREE", "EOIE"]);
    assert_eq!(signatures(&["index.threads=1"]), ["TREE"]);

    let version = repo.git_text(&["--version"], b"");
    assert!(
        version.starts_with("git version 2."),
        "these tests were qualified against git 2.53 and 2.56; found {version}"
    );
}
