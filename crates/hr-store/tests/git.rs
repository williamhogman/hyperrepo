//! The store against stock git: a tree record must reproduce the exact
//! bytes of the git tree object, in git's order, and hash to git's oid; a
//! blob must be stored under the oid git gives it.
//!
//! The repository is made by stock git in a temporary directory with a
//! hermetic environment: no user or system configuration, fixed identity
//! and dates.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use hr_core::{ContentId, LfsPointer, Mode, Oid, TreeEntryRef};
use hr_store::{BlobStore, RecordBuilder, TreeStore, content_id_of};

use common::{TempDir, lfs_id, synthetic_blob};

/// Runs git in `repo` with `stdin`, requires success, returns stdout.
fn git(repo: &Path, args: &[&str], stdin: &[u8]) -> Vec<u8> {
    let mut child = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("GIT_AUTHOR_NAME", "Hyperrepo Test")
        .env("GIT_AUTHOR_EMAIL", "test@hyperrepo.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "Hyperrepo Test")
        .env("GIT_COMMITTER_EMAIL", "test@hyperrepo.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .args(["-c", "core.protectHFS=false", "-c", "core.protectNTFS=false"])
        .args(["-c", "core.ignoreCase=false", "-c", "core.precomposeUnicode=false"])
        .args(["-c", "core.fsmonitor=false", "-c", "core.autocrlf=false"])
        .args(["-c", "init.defaultBranch=main", "-c", "gc.auto=0"])
        .args(args)
        .current_dir(repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Inputs here are far smaller than a pipe buffer, so writing all of
    // stdin before reading stdout cannot deadlock.
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_oid(repo: &Path, args: &[&str], stdin: &[u8]) -> Oid {
    String::from_utf8(git(repo, args, stdin)).unwrap().trim().parse().unwrap()
}

/// One entry of a raw git tree object: mode as written, name, oid.
struct RawEntry {
    raw_mode: u32,
    name: Vec<u8>,
    oid: Oid,
}

/// Parses the body of a git tree object: per entry the mode in octal, a
/// space, the name, a NUL and 20 oid bytes.
fn parse_git_tree(mut body: &[u8]) -> Vec<RawEntry> {
    let mut entries = Vec::new();
    while !body.is_empty() {
        let space = body.iter().position(|&b| b == b' ').unwrap();
        let raw_mode =
            u32::from_str_radix(std::str::from_utf8(&body[..space]).unwrap(), 8).unwrap();
        let nul = space + 1 + body[space + 1..].iter().position(|&b| b == 0).unwrap();
        let name = body[space + 1..nul].to_vec();
        let oid = Oid::from_slice(&body[nul + 1..nul + 21]).unwrap();
        entries.push(RawEntry { raw_mode, name, oid });
        body = &body[nul + 21..];
    }
    entries
}

/// Ingests the tree `oid` and everything below it from the repository:
/// records into `trees`, blob content into `blobs`. Returns what it saw,
/// path by path, for the comparison with `git ls-files`.
fn ingest(
    repo: &Path,
    oid: &Oid,
    prefix: &[u8],
    trees: &mut hr_store::TreeBatch<'_>,
    blobs: &mut hr_store::BlobBatch<'_>,
    raw_trees: &mut BTreeMap<Oid, Vec<u8>>,
    lfs_content: &BTreeMap<hr_core::Sha256, Vec<u8>>,
) {
    let body = git(repo, &["cat-file", "tree", &oid.to_string()], b"");
    let mut builder = RecordBuilder::new();
    for raw in parse_git_tree(&body) {
        let mode = Mode::canonicalize(raw.raw_mode).unwrap();
        let mut path = prefix.to_vec();
        path.extend_from_slice(&raw.name);
        let (size, lfs) = match mode {
            Mode::Tree => {
                path.push(b'/');
                ingest(repo, &raw.oid, &path, trees, blobs, raw_trees, lfs_content);
                (0, None)
            }
            Mode::Gitlink => (0, None),
            Mode::Regular | Mode::Executable | Mode::Symlink => {
                let content = git(repo, &["cat-file", "blob", &raw.oid.to_string()], b"");
                blobs.add(&ContentId::Blob(raw.oid), &content).unwrap();
                // A blob that is a canonical LFS pointer is shown as the
                // content it names: the mount's size and content id.
                match LfsPointer::parse(&content) {
                    Ok(pointer) if mode != Mode::Symlink => {
                        let real = &lfs_content[&pointer.sha256];
                        assert_eq!(real.len() as u64, pointer.size);
                        blobs.add(&ContentId::Lfs(pointer.sha256), real).unwrap();
                        (pointer.size, Some(pointer.sha256))
                    }
                    _ => (content.len() as u64, None),
                }
            }
        };
        let entry = TreeEntryRef::new(&raw.name, mode, raw.oid, size, lfs).unwrap();
        builder.push_with_raw_mode(&entry, raw.raw_mode).unwrap();
    }
    // The store checks the record against the oid git gave the tree.
    trees.add(builder.finish(oid).unwrap()).unwrap();
    raw_trees.insert(*oid, body);
}

#[test]
fn records_and_blobs_equal_what_stock_git_stores() {
    let root = TempDir::new("git");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "."], b"");

    // Names that exercise git's tree order: a directory `d` sorts as `d/`,
    // after `d-x` and `d.y` and before `d0`.
    let write = |path: &str, content: &[u8]| {
        let full = repo.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, content).unwrap();
    };
    write("README.md", b"# fixture\n");
    write("d/inner.txt", b"inner\n");
    write("d/deep/er/file.rs", &synthetic_blob(1, 5000));
    write("d-x", b"sorts before d/\n");
    write("d.y", b"sorts before d/ too\n");
    write("d0", b"sorts after d/\n");
    write("empty", b"");
    write("big.bin", &synthetic_blob(3, 200_000));
    write("run.sh", b"#!/bin/sh\necho hi\n");
    write("sp ace/\u{e9}t\u{e9}.txt", b"non-ascii name\n");
    let large = synthetic_blob(6, 50_000);
    let pointer = LfsPointer { sha256: lfs_id(&large), size: large.len() as u64 };
    write("assets/model.bin", &pointer.encode());
    std::os::unix::fs::symlink("d/inner.txt", repo.join("link")).unwrap();
    git(&repo, &["add", "--all"], b"");
    git(&repo, &["update-index", "--chmod=+x", "run.sh"], b"");
    // Two names that differ only in case. They go straight into the index:
    // the test host's file system may not be able to hold both.
    for (name, content) in [("UPPER", &b"case differs\n"[..]), ("upper", b"case differs too\n")] {
        let blob = git_oid(&repo, &["hash-object", "-w", "--stdin"], content);
        git(
            &repo,
            &["update-index", "--add", "--cacheinfo", &format!("100644,{blob},{name}")],
            b"",
        );
    }
    // A submodule entry, without a submodule: the tree stores a commit id.
    let commit = "1234567890123456789012345678901234567890";
    git(
        &repo,
        &["update-index", "--add", "--cacheinfo", &format!("160000,{commit},vendor/lib")],
        b"",
    );
    git(&repo, &["commit", "--quiet", "-m", "fixture"], b"");
    let root_tree = git_oid(&repo, &["rev-parse", "HEAD^{tree}"], b"");

    let trees = TreeStore::open(&root.join("trees")).unwrap();
    let blobs = BlobStore::open(&root.join("blobs")).unwrap();
    let mut tree_batch = trees.batch().unwrap();
    let mut blob_batch = blobs.batch().unwrap();
    let mut raw_trees = BTreeMap::new();
    let lfs_content = BTreeMap::from([(pointer.sha256, large.clone())]);
    ingest(&repo, &root_tree, b"", &mut tree_batch, &mut blob_batch, &mut raw_trees, &lfs_content);
    tree_batch.commit().unwrap();
    blob_batch.commit().unwrap();
    assert!(raw_trees.len() >= 7, "root, d, d/deep, d/deep/er, assets, sp ace, vendor");

    // Every record reproduces git's tree object byte for byte.
    let snapshot = trees.snapshot();
    for (oid, body) in &raw_trees {
        let view = snapshot.get(oid).unwrap();
        let mut rebuilt = Vec::new();
        view.write_git_tree(&mut rebuilt).unwrap();
        assert_eq!(&rebuilt, body, "tree {oid}");
        assert_eq!(view.git_tree_oid().unwrap(), *oid);
    }
    assert_eq!(snapshot.verify().unwrap(), raw_trees.len() as u64);

    // Every path git has in its index resolves through the store, name by
    // name from the root tree, to the mode and oid git recorded.
    let listing = git(&repo, &["ls-files", "--stage", "-z"], b"");
    let mut out = Vec::new();
    let mut paths = 0;
    for line in listing.split(|&b| b == 0).filter(|line| !line.is_empty()) {
        // `<mode> <oid> <stage>\t<path>`
        let tab = line.iter().position(|&b| b == b'\t').unwrap();
        let fields: Vec<&str> = std::str::from_utf8(&line[..tab]).unwrap().split(' ').collect();
        let mode = Mode::from_u32(u32::from_str_radix(fields[0], 8).unwrap()).unwrap();
        let oid: Oid = fields[1].parse().unwrap();
        let path = &line[tab + 1..];
        let mut tree = root_tree;
        let mut names = path.split(|&b| b == b'/').peekable();
        let entry = loop {
            let name = names.next().unwrap();
            let entry = snapshot
                .lookup(&tree, name)
                .unwrap()
                .unwrap_or_else(|| panic!("{} not found", String::from_utf8_lossy(path)));
            if names.peek().is_none() {
                break entry;
            }
            assert_eq!(entry.mode(), Mode::Tree);
            tree = *entry.oid();
        };
        assert_eq!((entry.mode(), *entry.oid()), (mode, oid), "{}", String::from_utf8_lossy(path));
        paths += 1;
        if mode == Mode::Gitlink {
            assert_eq!(entry.oid().to_string(), commit);
            continue;
        }
        // The blob the store holds under git's oid is git's content.
        blobs.get(&ContentId::Blob(oid), &mut out).unwrap();
        assert_eq!(out, git(&repo, &["cat-file", "blob", &oid.to_string()], b""));
        let blob_len =
            if entry.lfs().is_some() { pointer.encode().len() as u64 } else { entry.size() };
        assert_eq!(out.len() as u64, blob_len);
        if let Some(sha256) = entry.lfs() {
            assert_eq!(path, b"assets/model.bin");
            assert_eq!(entry.size(), large.len() as u64);
            blobs.get(&ContentId::Lfs(*sha256), &mut out).unwrap();
            assert_eq!(out, large);
        }
    }
    assert_eq!(paths, 15);
    // The order of a record is git's order: `d` (a directory) after `d.y`.
    let root_names: Vec<Vec<u8>> =
        snapshot.get(&root_tree).unwrap().iter().map(|e| e.unwrap().name().to_vec()).collect();
    let listed = git(&repo, &["ls-tree", "--name-only", "-z", "HEAD"], b"");
    let git_names: Vec<Vec<u8>> =
        listed.split(|&b| b == 0).filter(|n| !n.is_empty()).map(<[u8]>::to_vec).collect();
    assert_eq!(root_names, git_names);
    let position = |name: &[u8]| root_names.iter().position(|n| n == name).unwrap();
    assert!(position(b"d-x") < position(b"d.y") && position(b"d.y") < position(b"d"));
    assert!(position(b"d") < position(b"d0"));
}

#[test]
fn a_tree_with_an_old_style_mode_is_stored_under_gits_oid() {
    let root = TempDir::new("git-mode");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "."], b"");
    let blob = git_oid(&repo, &["hash-object", "-w", "--stdin"], b"group writable\n");
    // Git of long ago wrote 100664 for a group-writable file. Stock git
    // still reads such trees, as 100644, and `mktree` still writes them.
    let listing = format!("100664 blob {blob}\told\n");
    let tree = git_oid(&repo, &["mktree"], listing.as_bytes());
    let canonical = git_oid(&repo, &["mktree"], listing.replace("100664", "100644").as_bytes());
    assert_ne!(tree, canonical);

    let store = TreeStore::open(&root.join("trees")).unwrap();
    let entry = TreeEntryRef::new(b"old", Mode::Regular, blob, 15, None).unwrap();
    let mut builder = RecordBuilder::new();
    builder.push_with_raw_mode(&entry, 0o100_664).unwrap();
    let mut batch = store.batch().unwrap();
    assert!(batch.add(builder.finish(&tree).unwrap()).unwrap());
    // With the canonical mode the entries are the other tree.
    builder.push(&entry).unwrap();
    assert!(
        batch
            .add(builder.finish(&tree).unwrap())
            .unwrap_err()
            .to_string()
            .contains(&canonical.to_string())
    );
    builder.push(&entry).unwrap();
    assert!(batch.add(builder.finish(&canonical).unwrap()).unwrap());
    batch.commit().unwrap();

    let snapshot = store.snapshot();
    for oid in [tree, canonical] {
        let view = snapshot.get(&oid).unwrap();
        // The mount sees the canonical mode either way.
        assert_eq!(view.lookup(b"old").unwrap().unwrap().mode(), Mode::Regular);
        let mut body = Vec::new();
        view.write_git_tree(&mut body).unwrap();
        assert_eq!(body, git(&repo, &["cat-file", "tree", &oid.to_string()], b""));
    }
}

#[test]
fn blob_ids_equal_git_hash_object() {
    let root = TempDir::new("git-hash");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "."], b"");
    let like = ContentId::Blob(Oid::ZERO);
    for content in [
        Vec::new(),
        b"\n".to_vec(),
        b"blob 5\0hello".to_vec(),
        vec![0u8; 4096],
        synthetic_blob(11, 100_000),
        synthetic_blob(12, 100_000),
    ] {
        let oid = git_oid(&repo, &["hash-object", "--stdin"], &content);
        assert_eq!(content_id_of(&like, &content), ContentId::Blob(oid));
    }
}
