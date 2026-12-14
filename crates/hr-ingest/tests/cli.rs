//! The `hr-ingest` binary: what it prints, what it exits with, and that
//! what it stores equals git.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::process::Command;

use hr_core::LfsPointer;
use hr_ingest::{IngestStore, LfsPolicy};

use common::{Closure, Repo, assert_store_equals_git, content, write};

/// Runs the binary; returns whether it exited with 0, its standard
/// output and its standard error. Any failure must exit with 2.
fn hr_ingest(args: &[&OsStr]) -> (bool, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hr-ingest"));
    // Nothing of the caller's environment but the search path: the
    // command asks stock git which paths git-lfs filters, so `git` must
    // be found.
    command.args(args).env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_default());
    let _shared = common::children();
    let output = command.output().unwrap();
    let ok = output.status.success();
    assert!(ok || output.status.code() == Some(2), "exit status {:?}", output.status);
    (ok, String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
}

/// `name value` lines as a map of numbers.
fn fields(text: &str) -> HashMap<String, f64> {
    text.lines()
        .map(|line| {
            let (name, value) = line.split_once(' ').unwrap();
            (name.to_owned(), value.parse().unwrap())
        })
        .collect()
}

fn history(repo: &Repo) -> Vec<hr_core::Oid> {
    repo.commit_all(&[
        (0..30).map(|i| write(format!("dir{}/f{i}.txt", i % 4), content(i, 800))).collect(),
        vec![write("dir1/f1.txt", "changed\n"), write("new.txt", content(99, 2000))],
        vec![write("dir2/f2.txt", "changed again\n")],
    ])
}

#[test]
fn a_revision_and_a_range_are_ingested_and_reported() {
    let repo = Repo::init("cli");
    let commits = history(&repo);
    let store_dir = repo.beside("store");
    let (repo_arg, store_arg) = (repo.path(), store_dir.clone());
    let base: &[&OsStr] =
        &["--repo".as_ref(), repo_arg.as_os_str(), "--store".as_ref(), store_arg.as_os_str()];

    let ids: Vec<String> = commits.iter().map(ToString::to_string).collect();
    let tip = ids[2].as_str();

    // One commit, as text.
    let (ok, stdout, stderr) = hr_ingest(
        &[base, &["--rev".as_ref(), ids[0].as_ref(), "--threads".as_ref(), "2".as_ref()]].concat(),
    );
    assert!(ok, "{stderr}");
    let first = Closure::of(&repo, &commits[0]);
    let stats = fields(&stdout);
    assert_eq!(stats["commits"], 1.0);
    assert_eq!(stats["trees_read"], first.trees.len() as f64);
    assert_eq!(stats["trees_inserted"], first.trees.len() as f64);
    assert_eq!(stats["blobs_read"], first.blobs.len() as f64);
    assert_eq!(stats["blob_bytes"], first.blob_bytes() as f64);
    assert!(stats["wall_seconds"] > 0.0 && stats["objects_per_second"] > 0.0, "{stdout}");
    assert_eq!(stats.len(), 18, "{stdout}");

    // The rest of the history as a range, as JSON on one line.
    let range = format!("{}..{tip}", commits[0]);
    let (ok, stdout, stderr) =
        hr_ingest(&[base, &["--range".as_ref(), range.as_ref(), "--json".as_ref()]].concat());
    assert!(ok, "{stderr}");
    assert!(stdout.starts_with("{\"commits\":2,\"commits_present\":0,\"trees_read\":"), "{stdout}");
    assert!(stdout.ends_with("}\n") && stdout.lines().count() == 1, "{stdout}");
    let mut rest = Closure::of(&repo, &commits[1]);
    rest.extend(&Closure::of(&repo, &commits[2]));
    let rest = rest.minus(&first);
    assert!(stdout.contains(&format!("\"blobs_read\":{},", rest.blobs.len())), "{stdout}");
    assert!(stdout.contains(&format!("\"trees_read\":{},", rest.trees.len())), "{stdout}");

    // Both at once on a store that has it all: the whole history as a
    // range, then the tip, all present.
    let whole = format!("..{tip}");
    let (ok, stdout, stderr) = hr_ingest(
        &[base, &["--range".as_ref(), whole.as_ref(), "--rev".as_ref(), tip.as_ref()]].concat(),
    );
    assert!(ok, "{stderr}");
    let stats = fields(&stdout);
    assert_eq!((stats["commits"], stats["commits_present"]), (4.0, 4.0));
    assert_eq!(stats["trees_read"] + stats["blobs_read"] + stats["blob_headers_read"], 0.0);

    // What the binary stored is what git has, and the binary compacted
    // it: three runs of the binary left one tree run per tier and no
    // blob segment without an index.
    let store = IngestStore::open(&store_dir, LfsPolicy::Pointer).unwrap();
    for commit in &commits {
        assert_store_equals_git(&store, &repo, commit);
    }
    let blobs = store.blobs().stats();
    assert_eq!(blobs.unindexed_segments, 0, "{blobs:?}");
    assert!(blobs.index_runs >= 1, "{blobs:?}");
    // The library alone leaves what its batches wrote: the same three
    // ingests give three runs and three segments, none indexed.
    let source = hr_ingest::SourceRepo::open(&repo.path()).unwrap();
    let plain = IngestStore::open(&repo.beside("library-store"), LfsPolicy::Pointer).unwrap();
    let mut ingester = hr_ingest::Ingester::new(&source, &plain, common::options(2));
    for commit in &commits {
        ingester.ingest_commit(commit).unwrap();
    }
    let blobs = plain.blobs().stats();
    assert_eq!((blobs.segments, blobs.unindexed_segments, blobs.index_runs), (3, 3, 0));
    assert_eq!(plain.trees().stats().runs, 3);
    assert!(store.trees().stats().runs < 3, "{:?}", store.trees().stats());
}

#[test]
fn failures_exit_with_2_and_say_what_failed() {
    let repo = Repo::init("cli-errors");
    let commits = history(&repo);
    let store_dir = repo.beside("store");
    let (repo_arg, store_arg) = (repo.path(), store_dir.clone());
    let base: &[&OsStr] =
        &["--repo".as_ref(), repo_arg.as_os_str(), "--store".as_ref(), store_arg.as_os_str()];

    // A usage error prints the usage.
    let (ok, stdout, stderr) = hr_ingest(base);
    assert!(!ok && stdout.is_empty());
    assert!(
        stderr.contains("one of --rev and --range is required") && stderr.contains("usage:"),
        "{stderr}"
    );

    let ids: Vec<String> = commits.iter().map(ToString::to_string).collect();
    let tip = ids[2].as_str();

    // A name is not a commit id: commits are given by their full id.
    let (ok, stdout, stderr) = hr_ingest(&[base, &["--rev".as_ref(), "main".as_ref()]].concat());
    assert!(!ok && stdout.is_empty());
    assert!(stderr.contains("--rev takes full commit ids, not \"main\""), "{stderr}");
    // A commit that does not exist: named, and no store is created.
    let missing = "00000000000000000000000000000000000000aa";
    let (ok, stdout, stderr) = hr_ingest(&[base, &["--rev".as_ref(), missing.as_ref()]].concat());
    assert!(!ok && stdout.is_empty());
    assert!(stderr.contains(missing) && stderr.contains("is not in the source"), "{stderr}");
    assert!(!store_dir.exists());

    // Not a repository.
    let nowhere = repo.beside("nowhere");
    std::fs::create_dir(&nowhere).unwrap();
    let (ok, _, stderr) = hr_ingest(&[
        "--repo".as_ref(),
        nowhere.as_os_str(),
        "--store".as_ref(),
        store_arg.as_os_str(),
        "--rev".as_ref(),
        tip.as_ref(),
    ]);
    assert!(!ok);
    assert!(
        stderr.contains("cannot open the git repository") && stderr.contains("nowhere"),
        "{stderr}"
    );

    // A range whose start is not a first-parent ancestor of its end.
    let range = format!("{}..{}", commits[2], commits[0]);
    let (ok, _, stderr) = hr_ingest(&[base, &["--range".as_ref(), range.as_ref()]].concat());
    assert!(!ok);
    assert!(stderr.contains("is not a first-parent ancestor of"), "{stderr}");

    // The resolve policy with an LFS object that is not there: the
    // object and the path of its pointer are named.
    let pointer = LfsPointer { sha256: [0xab; 32].into(), size: 1234 };
    let with_pointer = repo.commit(vec![
        write(".gitattributes", "*.bin filter=lfs diff=lfs merge=lfs -text\n"),
        write("assets/big.bin", pointer.encode()),
    ]);
    let with_pointer_id = with_pointer.to_string();
    let lfs = format!("resolve:{}", repo.git_dir().join("lfs").display());
    let resolve_store = repo.beside("resolve-store");
    let resolve: Vec<&OsStr> = vec![
        "--repo".as_ref(),
        repo_arg.as_os_str(),
        "--store".as_ref(),
        resolve_store.as_os_str(),
        "--rev".as_ref(),
        with_pointer_id.as_ref(),
        "--lfs".as_ref(),
        lfs.as_ref(),
    ];
    // A git that cannot be started: the typed error of stock git, and
    // the program that was named.
    let no_git = repo.beside("no-such-git");
    let (ok, _, stderr) =
        hr_ingest(&[&resolve[..], &["--git".as_ref(), no_git.as_os_str()]].concat());
    assert!(!ok);
    assert!(stderr.contains("git check-attr failed: cannot start git"), "{stderr}");
    let (ok, _, stderr) = hr_ingest(&resolve);
    assert!(!ok);
    assert!(stderr.contains("1 LFS object(s) are missing"), "{stderr}");
    assert!(stderr.contains(&"ab".repeat(32)) && stderr.contains("(1234 bytes)"), "{stderr}");
    assert!(stderr.contains(&format!("{with_pointer}:assets/big.bin")), "{stderr}");

    // The same store under the other policy is refused.
    let (ok, _, stderr) = hr_ingest(&[
        "--repo".as_ref(),
        repo_arg.as_os_str(),
        "--store".as_ref(),
        resolve_store.as_os_str(),
        "--rev".as_ref(),
        with_pointer_id.as_ref(),
    ]);
    assert!(!ok);
    assert!(stderr.contains("was ingested with the LFS policy \"resolve\""), "{stderr}");

    // The pointer policy takes the same commit as it is.
    let (ok, _, stderr) = hr_ingest(
        &[
            base,
            &["--rev".as_ref(), with_pointer_id.as_ref(), "--lfs".as_ref(), "pointer".as_ref()],
        ]
        .concat(),
    );
    assert!(ok, "{stderr}");
}

/// A store that lost data stays in repair over runs of the binary, which
/// says so each time, until a run is told that the store is whole.
#[test]
fn mark_repaired_ends_the_repair_and_nothing_else_does() {
    let repo = Repo::init("cli-repair");
    let commits = history(&repo);
    let store_dir = repo.beside("store");
    let (repo_arg, store_arg) = (repo.path(), store_dir.clone());
    let whole = format!("..{}", commits[2]);
    let run: Vec<&OsStr> = vec![
        "--repo".as_ref(),
        repo_arg.as_os_str(),
        "--store".as_ref(),
        store_arg.as_os_str(),
        "--range".as_ref(),
        whole.as_ref(),
    ];
    let (ok, _, stderr) = hr_ingest(&run);
    assert!(ok && stderr.is_empty(), "{stderr}");

    // One bit of a segment's trailer: the next open sets the file aside.
    let segment = std::fs::read_dir(store_dir.join("blobs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "seg"))
        .unwrap();
    let mut bytes = std::fs::read(&segment).unwrap();
    let at = bytes.len() - 20;
    bytes[at] ^= 0x01;
    std::fs::write(&segment, bytes).unwrap();

    let marker = store_dir.join("REPAIR");
    for _ in 0..2 {
        let (ok, stdout, stderr) = hr_ingest(&run);
        assert!(ok, "{stderr}");
        assert!(stderr.contains("the store lost data to damage"), "{stderr}");
        assert!(marker.is_file(), "the store stays in repair until it is told otherwise");
        // In repair every commit is walked in full: none counts as present.
        assert_eq!(fields(&stdout)["commits_present"], 0.0, "{stdout}");
    }
    let (ok, _, stderr) = hr_ingest(&[&run[..], &["--mark-repaired".as_ref()]].concat());
    assert!(ok, "{stderr}");
    assert!(!marker.exists(), "--mark-repaired removes the marker");
    let (ok, stdout, stderr) = hr_ingest(&run);
    assert!(ok && stderr.is_empty(), "{stderr}");
    assert_eq!(fields(&stdout)["commits_present"], 3.0, "{stdout}");
    let store = IngestStore::open(&store_dir, LfsPolicy::Pointer).unwrap();
    assert!(!store.needs_repair());
    for commit in &commits {
        assert_store_equals_git(&store, &repo, commit);
    }
}
