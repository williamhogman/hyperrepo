//! Drills that need a process of their own: an ingest that is killed, an
//! ingest whose store files cannot grow, and an ingest started in an
//! environment that tries to change what git answers. The process is
//! the `hr-ingest` binary.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hr_core::{EntryKind, LfsPointer, Oid, Sha256};
use hr_ingest::{IngestStore, Ingester, LfsPolicy, SourceRepo};
use hr_store::{BlobSnapshot, TreeSnapshot};

use common::{
    Change, Repo, Resolved, assert_store_equals_git, children, compare_with_git, content, options,
    without_children, write,
};

/// The binary, told to ingest the whole first-parent history of `tip`
/// from `repo` into the store `root` on two threads.
fn ingest_range(repo: &Repo, root: &Path, tip: &Oid) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hr-ingest"));
    command.arg("--repo").arg(repo.path()).arg("--store").arg(root).args([
        "--range",
        &format!("..{tip}"),
        "--threads",
        "2",
    ]);
    command
}

/// Bytes that do not compress: what a store file needs to grow by the
/// length of its content.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// A history of `count` commits, each with a new file in one of a few
/// directories and a new version of a shared file. The new files do not
/// compress; the shared ones do.
fn history(repo: &Repo, count: u64) -> Vec<Oid> {
    let changes: Vec<Vec<Change>> = (0..count)
        .map(|i| {
            vec![
                write(format!("dir{}/sub{}/f{i}.txt", i % 7, i % 3), noise(i + 1, 4000)),
                write(format!("shared/g{}.txt", i % 11), content(1000 + i, 900)),
            ]
        })
        .collect();
    repo.commit_all(&changes)
}

/// The root tree of every commit of the first-parent history of `tip`,
/// oldest first, as stock git lists them.
fn root_trees(repo: &Repo, tip: &Oid) -> Vec<Oid> {
    let out =
        repo.git(&["log", "--first-parent", "--reverse", "--format=%T", &tip.to_string()], b"");
    String::from_utf8(out).unwrap().lines().map(|line| line.parse().unwrap()).collect()
}

/// The closure rule below `tree`: the record of every tree below it and
/// the content of every file below it are in the stores.
fn closure_holds(
    trees: &TreeSnapshot,
    blobs: &BlobSnapshot,
    tree: &Oid,
    checked: &mut HashSet<Oid>,
) -> Result<(), String> {
    if !checked.insert(*tree) {
        return Ok(());
    }
    let view = trees.get(tree).map_err(|error| format!("tree {tree}: {error}"))?;
    for entry in view.iter() {
        let entry = entry.map_err(|error| format!("tree {tree}: {error}"))?;
        match entry.kind() {
            EntryKind::Tree => closure_holds(trees, blobs, entry.oid(), checked)?,
            EntryKind::Gitlink => {}
            EntryKind::File | EntryKind::Symlink => {
                let id = entry.content_id().ok_or("an entry without content")?;
                if blobs.info(&id).is_none() {
                    return Err(format!(
                        "blob {} below the held tree {tree} is missing",
                        entry.oid()
                    ));
                }
            }
        }
    }
    Ok(())
}

/// What an interrupted ingest must leave: a store that opens without
/// damage, in which every root tree that is held has everything below
/// it, and which the next ingest completes. Returns how many of the
/// commits were held before that next ingest.
fn assert_left_whole_and_resumable(repo: &Repo, root: &Path, commits: &[Oid], what: &str) -> usize {
    let tip = commits.last().unwrap();
    let store = without_children(|| IngestStore::open(root, LfsPolicy::Pointer)).unwrap();
    assert!(store.damage().is_empty() && !store.needs_repair(), "{what}: {:?}", store.damage());
    let held = {
        let (trees, blobs) = (store.trees().snapshot(), store.blobs().snapshot());
        let mut checked = HashSet::new();
        let mut held = 0;
        for tree in root_trees(repo, tip) {
            if trees.contains(&tree) {
                held += 1;
                closure_holds(&trees, &blobs, &tree, &mut checked).unwrap_or_else(|broken| {
                    panic!("{what}: the closure rule is broken: {broken}")
                });
            }
        }
        held
    };
    let source = SourceRepo::open(&repo.path()).unwrap();
    let stats = Ingester::new(&source, &store, options(2)).ingest_range(None, tip).unwrap();
    assert_eq!(stats.commits_present, held as u64, "{what}: what was held is not read again");
    for commit in [commits[0], commits[commits.len() / 2], *tip] {
        assert_store_equals_git(&store, repo, &commit);
    }
    held
}

/// An ingest of a range, and the compaction the binary ends with, is
/// killed (SIGKILL) at moments spread over the time it takes. Whatever
/// was reached, no tree record is in the store without everything below
/// it, the commits of a batch are there together or not at all, and the
/// next ingest completes the range.
#[test]
fn a_killed_ingest_leaves_no_tree_without_what_is_below_it() {
    const ROUNDS: u32 = 12;
    let repo = Repo::init("drill-kill");
    let commits = history(&repo, 240);
    let tip = *commits.last().unwrap();
    // Runs the ingest in a child; with a delay, kills it after that
    // long. Returns whether the child was still running then.
    let run = |root: &Path, kill_after: Option<Duration>| -> bool {
        let _children = children();
        let mut child = ingest_range(&repo, root, &tip)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        match kill_after {
            None => {
                assert!(child.wait().unwrap().success(), "the undisturbed ingest failed");
                false
            }
            Some(delay) => {
                std::thread::sleep(delay);
                let running = child.try_wait().unwrap().is_none();
                child.kill().unwrap();
                child.wait().unwrap();
                running
            }
        }
    };
    let started = Instant::now();
    run(&repo.beside("undisturbed"), None);
    let whole = started.elapsed();
    assert_eq!(
        assert_left_whole_and_resumable(
            &repo,
            &repo.beside("undisturbed"),
            &commits,
            "undisturbed"
        ),
        commits.len()
    );

    let (mut killed, mut partial) = (0, 0);
    for round in 0..ROUNDS {
        let root = repo.beside(&format!("store-{round}"));
        let delay = whole * round / ROUNDS;
        let was_running = run(&root, Some(delay));
        killed += u32::from(was_running);
        let what = format!("killed after {delay:?} of {whole:?}");
        let held = assert_left_whole_and_resumable(&repo, &root, &commits, &what);
        // A batch of 64 commits is one atomic run of tree records.
        assert!(held.is_multiple_of(64) || held == commits.len(), "{what}: {held} commits held");
        partial += u32::from(held != 0 && held != commits.len());
        println!("{what}: still running {was_running}, {held} of {} commits held", commits.len());
    }
    println!(
        "{killed} of {ROUNDS} ingests were killed before their end, {partial} between batches"
    );
    assert!(killed > 0, "no ingest was killed before its end: the drill did not run");
}

/// The files of the store cannot grow beyond a limit (`ulimit -f`), so a
/// write to the store fails in the middle of an ingest. With a limit
/// below what one commit needs, the ingest returns an error, the store
/// keeps the closure rule, and the next ingest, without the limit,
/// completes the range. With a limit that one commit fits under and a
/// batch of 64 does not, the batch fails, the range is completed one
/// commit at a time, and it is the compaction after it that fails.
#[test]
fn a_store_that_cannot_grow_fails_the_ingest_and_the_next_one_resumes() {
    let repo = Repo::init("drill-limit");
    let commits = history(&repo, 150);
    let tip = *commits.last().unwrap();
    // In blocks of 512 bytes. The signal that comes with the limit is
    // ignored, so the write returns its error.
    const SCRIPT: &str = "trap '' XFSZ; ulimit -f \"$1\" || exit 70; shift; exec \"$@\"";
    // One commit brings about 5,000 bytes that do not compress.
    for (blocks, fits_one_commit) in [("2", false), ("8", false), ("32", true)] {
        let root = repo.beside(&format!("store-{blocks}"));
        let limited = ingest_range(&repo, &root, &tip);
        let output = {
            let _children = children();
            Command::new("sh")
                .args(["-c", SCRIPT, "sh", blocks])
                .arg(limited.get_program())
                .args(limited.get_args())
                .output()
                .unwrap()
        };
        let said = String::from_utf8_lossy(&output.stderr);
        let what = format!("store files limited to {blocks} blocks");
        assert_eq!(
            output.status.code(),
            Some(2),
            "{what}: {said}; the store's files: {:?}",
            common::store_files(&root)
        );
        assert!(said.contains("File too large"), "{what}: {said}");
        let held = assert_left_whole_and_resumable(&repo, &root, &commits, &what);
        assert_eq!(held == commits.len(), fits_one_commit, "{what}: {held} commits held");
        println!("{what}: {held} commits held; the ingest said: {}", said.trim());
    }
}

/// The user's and the system's attribute files do not count: an ingest
/// started with a home directory whose git configuration makes every
/// `.bin` file an LFS file answers as it does everywhere else.
#[test]
fn the_attribute_files_of_the_user_do_not_count() {
    let repo = Repo::init("drill-home");
    let pointer = LfsPointer { sha256: Sha256::from_bytes([7; 32]), size: 1234 }.encode();
    let commit = repo.commit(vec![write("a.bin", &pointer)]);
    let home = repo.beside("home");
    let config = home.join(".config");
    std::fs::create_dir_all(config.join("git")).unwrap();
    std::fs::write(config.join("git").join("attributes"), "*.bin filter=lfs\n").unwrap();
    let global = home.join("gitconfig");
    let other = home.join("more-attributes");
    std::fs::write(&other, "*.bin filter=lfs\n").unwrap();
    std::fs::write(&global, format!("[core]\n\tattributesFile = {}\n", other.display())).unwrap();
    let hostile = |command: &mut Command| {
        command
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env("GIT_CONFIG_GLOBAL", &global)
            .env_remove("GIT_CONFIG_NOSYSTEM")
            .env_remove("GIT_ATTR_NOSYSTEM");
    };

    // The premise: a git that reads this home filters the file.
    let mut git = Command::new("git");
    git.args(["check-attr", &format!("--source={commit}"), "filter", "--", "a.bin"])
        .current_dir(repo.path());
    hostile(&mut git);
    let answer = {
        let _children = children();
        git.output().unwrap()
    };
    assert_eq!(String::from_utf8_lossy(&answer.stdout), "a.bin: filter: lfs\n", "stock git");

    let root = repo.beside("store");
    let lfs_dir = repo.git_dir().join("lfs");
    let mut child = Command::new(env!("CARGO_BIN_EXE_hr-ingest"));
    child.arg("--repo").arg(repo.path()).arg("--store").arg(&root).args([
        "--rev",
        &commit.to_string(),
        "--lfs",
        &format!("resolve:{}", lfs_dir.display()),
    ]);
    hostile(&mut child);
    let output = {
        let _children = children();
        child.output().unwrap()
    };
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    // Git was asked about the one file and did not call it an LFS file.
    assert!(
        said.contains("lfs_attribute_queries 1\n") && said.contains("lfs_pointers 0\n"),
        "{said}"
    );
    let policy = LfsPolicy::Resolve { lfs_dir };
    let store = without_children(|| IngestStore::open(&root, policy)).unwrap();
    let differences = compare_with_git(&store, &repo, &commit, &Resolved::new());
    assert!(differences.is_empty(), "{differences:?}");
}
