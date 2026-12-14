//! Independent review harness (correctness and durability lens).
//!
//! Shares no helper with the builder's tests. Histories are built with
//! stock git plumbing; what the store holds after an ingest is compared
//! with `git ls-tree -r -t` and `git cat-file`, and, for LFS, with the
//! files of a plain stock checkout made with git-lfs. Three of the
//! tests are the review's findings: each asserted agreement with stock
//! git and failed until the defect was repaired. They are kept, under
//! names that state the rule, as the regression tests of those repairs.

// A review harness: demonstrations, not product code. Test helpers outside
// `#[test]` functions may unwrap and panic, and style lints are off.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::semicolon_if_nothing_returned,
    clippy::collapsible_if,
    clippy::useless_vec,
    clippy::needless_pass_by_value,
    clippy::type_complexity,
    clippy::too_many_lines
)]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use hr_core::{ContentId, Mode, Oid};
use hr_ingest::{IngestOptions, IngestStore, Ingester, LfsPolicy, SourceRepo};

/// hr-store's writer lock is held by a forked child until it execs; no
/// store is opened while a git child is being started (see the builder's
/// note on `StoreError::Locked`).
static CHILDREN: Mutex<()> = Mutex::new(());

struct Tmp(PathBuf);

impl Tmp {
    fn new(label: &str) -> Tmp {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("hr-ingest-review-{}-{n}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Tmp(path.canonicalize().unwrap())
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git_in(dir: &Path, home: &Path, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>, String> {
    let _gate = CHILDREN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut child = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("GIT_AUTHOR_NAME", "Review")
        .env("GIT_AUTHOR_EMAIL", "review@hyperrepo.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "Review")
        .env("GIT_COMMITTER_EMAIL", "review@hyperrepo.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .args(["-c", "core.protectHFS=false", "-c", "core.protectNTFS=false"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    let input = stdin.to_vec();
    let feeder = std::thread::spawn(move || {
        let _ = pipe.write_all(&input);
    });
    let output = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)))
    }
}

struct Repo {
    tmp: Tmp,
    dir: PathBuf,
}

impl Repo {
    fn bare(label: &str) -> Repo {
        let tmp = Tmp::new(label);
        let dir = tmp.0.join("repo.git");
        std::fs::create_dir(&dir).unwrap();
        git_in(&dir, &tmp.0, &["init", "--quiet", "--bare", "."], b"").unwrap();
        Repo { tmp, dir }
    }

    fn git(&self, args: &[&str], stdin: &[u8]) -> Vec<u8> {
        git_in(&self.dir, &self.tmp.0, args, stdin).unwrap()
    }

    fn oid(&self, args: &[&str], stdin: &[u8]) -> Oid {
        String::from_utf8(self.git(args, stdin)).unwrap().trim().parse().unwrap()
    }

    fn blob(&self, content: &[u8]) -> Oid {
        self.oid(&["hash-object", "-w", "--stdin"], content)
    }

    fn commit(&self, tree: &Oid, parents: &[Oid], message: &str) -> Oid {
        let mut args = vec!["commit-tree".to_owned(), "-m".to_owned(), message.to_owned()];
        for parent in parents {
            args.push("-p".to_owned());
            args.push(parent.to_string());
        }
        args.push(tree.to_string());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.oid(&args, b"")
    }
}

enum Node {
    Dir(BTreeMap<Vec<u8>, Node>),
    Leaf {
        raw_mode: &'static str,
        oid: Oid,
    },
    /// A subtree by oid, written or not.
    Tree(Oid),
}

fn mktree(repo: &Repo, entries: &BTreeMap<Vec<u8>, Node>) -> Oid {
    let mut input = Vec::new();
    for (name, node) in entries {
        let (mode, kind, oid) = match node {
            Node::Dir(children) => ("40000", "tree", mktree(repo, children)),
            Node::Tree(oid) => ("40000", "tree", *oid),
            Node::Leaf { raw_mode, oid } => {
                (*raw_mode, if *raw_mode == "160000" { "commit" } else { "blob" }, *oid)
            }
        };
        input.extend_from_slice(format!("{mode} {kind} {oid}\t").as_bytes());
        input.extend_from_slice(name);
        input.push(0);
    }
    repo.oid(&["mktree", "-z", "--missing"], &input)
}

/// What stock git lists for a commit: (path, canonical mode, oid), trees
/// included, in `ls-tree -r -t` order.
fn git_listing(repo: &Repo, commit: &Oid) -> Vec<(Vec<u8>, Mode, Oid)> {
    let out = repo.git(&["ls-tree", "-r", "-t", "-z", "--full-tree", &commit.to_string()], b"");
    out.split(|&b| b == 0)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let tab = line.iter().position(|&b| b == b'\t').unwrap();
            let head = std::str::from_utf8(&line[..tab]).unwrap();
            let mut parts = head.split(' ');
            let raw = u32::from_str_radix(parts.next().unwrap(), 8).unwrap();
            let _kind = parts.next().unwrap();
            let oid: Oid = parts.next().unwrap().parse().unwrap();
            (line[tab + 1..].to_vec(), Mode::canonicalize(raw).unwrap(), oid)
        })
        .collect()
}

/// What the store lists for a root tree, by a depth-first walk of its
/// records, with the size and LFS id each entry reports.
fn store_listing(
    store: &IngestStore,
    root: &Oid,
) -> Result<Vec<(Vec<u8>, Mode, Oid, u64, Option<hr_core::Sha256>)>, String> {
    fn walk(
        store: &IngestStore,
        tree: &Oid,
        prefix: &[u8],
        out: &mut Vec<(Vec<u8>, Mode, Oid, u64, Option<hr_core::Sha256>)>,
    ) -> Result<(), String> {
        let snapshot = store.trees().snapshot();
        let view = snapshot
            .get(tree)
            .map_err(|e| format!("tree {tree} at {:?}: {e}", String::from_utf8_lossy(prefix)))?;
        for entry in view.iter() {
            let entry = entry.map_err(|e| e.to_string())?;
            let mut path = prefix.to_vec();
            path.extend_from_slice(entry.name());
            out.push((
                path.clone(),
                entry.mode(),
                *entry.oid(),
                entry.size(),
                entry.lfs().copied(),
            ));
            if entry.mode() == Mode::Tree {
                path.push(b'/');
                walk(store, entry.oid(), &path, out)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(store, root, b"", &mut out)?;
    Ok(out)
}

/// The store holds exactly what git lists for `commit`, and every blob's
/// bytes and size are those of `git cat-file`.
fn assert_commit_equals_git(repo: &Repo, store: &IngestStore, commit: &Oid) {
    let root = repo.oid(&["rev-parse", &format!("{commit}^{{tree}}")], b"");
    let git = git_listing(repo, commit);
    let ours = store_listing(store, &root).unwrap_or_else(|e| panic!("commit {commit}: {e}"));
    let ours_plain: Vec<(Vec<u8>, Mode, Oid)> =
        ours.iter().map(|(path, mode, oid, ..)| (path.clone(), *mode, *oid)).collect();
    assert!(ours_plain == git, "commit {commit}: store listing differs from git ls-tree -r -t");
    let mut content = Vec::new();
    for (path, mode, oid, size, lfs) in &ours {
        assert!(lfs.is_none(), "pointer policy never resolves");
        match mode {
            Mode::Tree | Mode::Gitlink => assert_eq!(*size, 0),
            _ => {
                let expected = repo.git(&["cat-file", "blob", &oid.to_string()], b"");
                store.blobs().get(&ContentId::Blob(*oid), &mut content).unwrap_or_else(|e| {
                    panic!("commit {commit}: {:?}: {e}", String::from_utf8_lossy(path))
                });
                assert!(content == expected, "content of {:?}", String::from_utf8_lossy(path));
                assert_eq!(
                    *size,
                    expected.len() as u64,
                    "size of {:?}",
                    String::from_utf8_lossy(path)
                );
            }
        }
    }
}

fn leaf(repo: &Repo, mode: &'static str, content: &[u8]) -> Node {
    Node::Leaf { raw_mode: mode, oid: repo.blob(content) }
}

fn dir_of(entries: Vec<(&[u8], Node)>) -> BTreeMap<Vec<u8>, Node> {
    entries.into_iter().map(|(name, node)| (name.to_vec(), node)).collect()
}

/// Merges, a renamed directory, symlinks to directories and files, a
/// dangling symlink, a gitlink, old modes, high bytes, repeated content
/// and an empty file: every commit of the first-parent chain, the side
/// branch and the merge equal git, in several batch shapes.
#[test]
fn history_with_merges_renames_and_symlinks_equals_git() {
    let repo = Repo::bare("history");
    let sub = || {
        dir_of(vec![
            (b"b.txt", leaf(&repo, "100644", b"b\n")),
            (b"deep", Node::Dir(dir_of(vec![(b"c.txt", leaf(&repo, "100644", b"c\n"))]))),
        ])
    };
    let base = |readme: &[u8], dir_name: &'static [u8]| {
        dir_of(vec![
            (b"README", leaf(&repo, "100644", readme)),
            (
                dir_name,
                Node::Dir(dir_of(vec![
                    (b"a.txt", leaf(&repo, "100644", b"a\n")),
                    (b"sub", Node::Dir(sub())),
                    (b"same-as-readme", leaf(&repo, "100644", readme)),
                ])),
            ),
            (b"dir.txt", leaf(&repo, "100644", b"sorts before dir/\n")),
            (b"dir0", leaf(&repo, "100644", b"sorts after dir/\n")),
            (b"exec.sh", leaf(&repo, "100755", b"#!/bin/sh\n")),
            (b"link-to-dir", leaf(&repo, "120000", b"dir")),
            (b"link-to-file", leaf(&repo, "120000", b"README")),
            (b"dangling", leaf(&repo, "120000", b"no/such/target")),
            (b"old-mode", leaf(&repo, "100664", b"group writable in an old tree\n")),
            (b"empty-file", leaf(&repo, "100644", b"")),
            (
                b"module",
                Node::Leaf {
                    raw_mode: "160000",
                    oid: "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
                },
            ),
            (b"h\xc3\xa9\xff\x80", leaf(&repo, "100644", b"high bytes\n")),
            (b"big", leaf(&repo, "100644", &b"0123456789abcdef".repeat(40_000))),
        ])
    };
    let c1 = repo.commit(&mktree(&repo, &base(b"one\n", b"dir")), &[], "c1");
    // The directory moves: the same tree oid under a new name.
    let c2 = repo.commit(&mktree(&repo, &base(b"two\n", b"moved")), &[c1], "c2");
    let mut side_tree = base(b"one\n", b"dir");
    side_tree.insert(
        b"side".to_vec(),
        Node::Dir(dir_of(vec![(b"s.txt", leaf(&repo, "100644", b"side\n"))])),
    );
    let s1 = repo.commit(&mktree(&repo, &side_tree), &[c1], "side");
    let mut merged = base(b"two\n", b"moved");
    merged.insert(
        b"side".to_vec(),
        Node::Dir(dir_of(vec![(b"s.txt", leaf(&repo, "100644", b"side\n"))])),
    );
    let merge = repo.commit(&mktree(&repo, &merged), &[c2, s1], "merge");
    let mut after = base(b"three\n", b"moved");
    after.insert(
        b"link-to-dir".to_vec(),
        Node::Dir(dir_of(vec![(b"now-a-dir", leaf(&repo, "100644", b"x"))])),
    );
    let c4 = repo.commit(&mktree(&repo, &after), &[merge], "symlink becomes a directory");
    let chain = [c1, c2, merge, c4];

    for (label, per_batch, threads) in
        [("one batch", 64, 4), ("batches of one", 1, 1), ("batches of two", 2, 3)]
    {
        let tmp = Tmp::new(label);
        let source = SourceRepo::open(&repo.dir).unwrap();
        let store = IngestStore::open(&tmp.0.join("store"), LfsPolicy::Pointer).unwrap();
        let options =
            IngestOptions { threads, commits_per_batch: per_batch, ..IngestOptions::default() };
        let mut ingester = Ingester::new(&source, &store, options);
        let stats = ingester.ingest_range(None, &c4).unwrap();
        assert_eq!(stats.commits, 4, "{label}: first-parent chain");
        for commit in &chain {
            assert_commit_equals_git(&repo, &store, commit);
        }
        // The side commit is not on the first-parent chain; its own tree
        // is new only in `side/`... which the merge already brought in.
        ingester.ingest_commit(&s1).unwrap();
        assert_commit_equals_git(&repo, &store, &s1);
        // Again: nothing new, nothing changed.
        let again = ingester.ingest_range(None, &c4).unwrap();
        assert_eq!((again.trees_inserted, again.blobs_inserted), (0, 0), "{label}");
        assert_eq!(store.trees().snapshot().verify().unwrap(), store.trees().stats().records);
        store.blobs().snapshot().verify(2).unwrap();
        drop(ingester);
        drop(store);
        // And after a reopen.
        let store = IngestStore::open(&tmp.0.join("store"), LfsPolicy::Pointer).unwrap();
        for commit in chain.iter().chain([&s1]) {
            assert_commit_equals_git(&repo, &store, commit);
        }
    }
}

/// Stock git knows the empty tree without an object file for it
/// (`git commit-tree 4b825dc...` works in a fresh repository, and
/// `ls-tree`, `cat-file` and `checkout` read such commits). Ingest must
/// read what git reads.
///
/// Review finding (repaired): the object database handle has no such
/// built-in, so both commits failed with "not in the source repository".
/// Ingest now answers for the empty tree itself, as git does.
#[test]
fn the_empty_tree_is_ingested_without_an_object_file() {
    let repo = Repo::bare("virtual-empty");
    let empty: Oid = "4b825dc642cb6eb9a060e54bf8d69288fbee4904".parse().unwrap();
    // A commit of nothing, and a commit with an empty directory entry.
    let nothing = repo.commit(&empty, &[], "empty root");
    let with_dir = mktree(
        &repo,
        &dir_of(vec![(b"file", leaf(&repo, "100644", b"x\n")), (b"empty-dir", Node::Tree(empty))]),
    );
    let holds_empty = repo.commit(&with_dir, &[nothing], "empty directory");
    assert!(
        !repo.dir.join("objects/4b/825dc642cb6eb9a060e54bf8d69288fbee4904").exists(),
        "the scenario needs the empty tree to have no object file"
    );
    // Stock git reads both commits.
    assert!(git_listing(&repo, &nothing).is_empty());
    assert_eq!(git_listing(&repo, &holds_empty).len(), 2);
    repo.git(&["fsck", "--no-dangling", "--no-progress"], b"");

    let tmp = Tmp::new("virtual-empty-store");
    let source = SourceRepo::open(&repo.dir).unwrap();
    let store = IngestStore::open(&tmp.0.join("store"), LfsPolicy::Pointer).unwrap();
    let mut ingester = Ingester::new(&source, &store, IngestOptions::default());
    let mut failures = Vec::new();
    for (label, commit) in [("empty root tree", nothing), ("empty directory entry", holds_empty)] {
        match ingester.ingest_commit(&commit) {
            Ok(_) => assert_commit_equals_git(&repo, &store, &commit),
            Err(error) => failures.push(format!("{label}: {error}")),
        }
    }
    assert!(
        failures.is_empty(),
        "stock git reads these commits, ingest refuses them: {failures:#?}"
    );
}

/// Under the Resolve policy the store must show, for every path, the bytes
/// a plain stock checkout with git-lfs has in its work tree. The fixture
/// is made by stock git and git-lfs 3.x; the expected bytes are read from
/// the checked-out files.
///
/// Review finding (repaired): pointers were resolved per blob, whatever
/// the attributes of the path, and only in the canonical spelling. They
/// are now resolved per file, where stock `git check-attr` says git-lfs
/// filters the path and git-lfs's own decoder accepts the blob.
#[test]
fn the_resolve_policy_shows_what_a_stock_git_lfs_checkout_has() {
    // The comparison needs a real git-lfs. Without one the test fails:
    // a test that returns early is reported as passed, and nothing would
    // say that the comparison did not run (R-TEST-RUN-NOT-READ).
    assert!(
        Command::new("git-lfs").arg("version").output().is_ok_and(|output| output.status.success()),
        "git-lfs is not installed: the comparison with a git-lfs checkout cannot run"
    );
    let tmp = Tmp::new("lfs-checkout");
    let work = tmp.0.join("work");
    std::fs::create_dir(&work).unwrap();
    let git = |args: &[&str], stdin: &[u8]| git_in(&work, &tmp.0, args, stdin).unwrap();
    git(&["init", "--quiet", "."], b"");
    for (key, value) in [
        ("filter.lfs.clean", "git-lfs clean -- %f"),
        ("filter.lfs.smudge", "git-lfs smudge -- %f"),
        ("filter.lfs.process", "git-lfs filter-process"),
        ("filter.lfs.required", "true"),
    ] {
        git(&["config", key, value], b"");
    }
    std::fs::write(work.join(".gitattributes"), "*.bin filter=lfs diff=lfs merge=lfs -text\n")
        .unwrap();
    let asset: Vec<u8> = (0..5000u32).flat_map(u32::to_le_bytes).collect();
    std::fs::write(work.join("asset.bin"), &asset).unwrap();
    std::fs::write(work.join("plain.txt"), "plain text\n").unwrap();
    git(&["add", ".gitattributes", "asset.bin", "plain.txt"], b"");
    // The pointer git-lfs wrote for asset.bin.
    let pointer = git(&["cat-file", "blob", ":asset.bin"], b"");
    assert!(pointer.starts_with(b"version https://git-lfs.github.com/spec/v1\n"));
    // 1. The same bytes at a path without filter=lfs: documentation that
    //    quotes a pointer, a test fixture. Stock git shows the text.
    std::fs::write(work.join("pointer-example.txt"), &pointer).unwrap();
    git(&["add", "pointer-example.txt"], b"");
    // 2. A pointer in the older spelling git-lfs still reads, at an LFS
    //    path: stock git shows the content.
    let legacy = String::from_utf8(pointer.clone())
        .unwrap()
        .replace("https://git-lfs.github.com/spec/v1", "https://hawser.github.com/spec/v1");
    let legacy_blob =
        String::from_utf8(git(&["hash-object", "-w", "--stdin"], legacy.as_bytes())).unwrap();
    git(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{},legacy.bin", legacy_blob.trim()),
        ],
        b"",
    );
    git(&["commit", "--quiet", "-m", "lfs fixture"], b"");
    let head: Oid =
        String::from_utf8(git(&["rev-parse", "HEAD"], b"")).unwrap().trim().parse().unwrap();
    let root: Oid =
        String::from_utf8(git(&["rev-parse", "HEAD^{tree}"], b"")).unwrap().trim().parse().unwrap();

    // A plain stock checkout of the commit.
    for name in ["asset.bin", "plain.txt", "pointer-example.txt"] {
        std::fs::remove_file(work.join(name)).unwrap();
    }
    git(&["reset", "--quiet", "--hard", "HEAD"], b"");
    // (`git status` lists legacy.bin as modified in the stock checkout
    // too: cleaning it again gives the current spelling. What matters
    // here is the bytes of the files.)
    assert!(std::fs::read(work.join("asset.bin")).unwrap() == asset, "git-lfs smudged asset.bin");
    assert!(std::fs::read(work.join("legacy.bin")).unwrap() == asset, "git-lfs smudged legacy.bin");
    assert!(
        std::fs::read(work.join("pointer-example.txt")).unwrap() == pointer,
        "no filter, no smudge"
    );

    let source = SourceRepo::open(&work).unwrap();
    let store = IngestStore::open(
        &tmp.0.join("store"),
        LfsPolicy::Resolve { lfs_dir: work.join(".git/lfs") },
    )
    .unwrap();
    let mut ingester = Ingester::new(&source, &store, IngestOptions::default());
    ingester.ingest_commit(&head).expect("every object is present locally");

    let listing = store_listing(&store, &root).unwrap();
    let mut differing = Vec::new();
    let mut content = Vec::new();
    for (path, mode, oid, size, lfs) in &listing {
        if *mode == Mode::Tree {
            continue;
        }
        let name = String::from_utf8(path.clone()).unwrap();
        let on_disk = std::fs::read(work.join(&name)).unwrap();
        let id = lfs.map_or(ContentId::Blob(*oid), ContentId::Lfs);
        store.blobs().get(&id, &mut content).unwrap();
        if content != on_disk || *size != on_disk.len() as u64 {
            differing.push(format!(
                "{name}: stock checkout has {} bytes, the store shows {} bytes (size field {size}, lfs {})",
                on_disk.len(),
                content.len(),
                lfs.is_some()
            ));
        }
    }
    assert!(
        differing.is_empty(),
        "paths whose content differs from the stock checkout: {differing:#?}"
    );
}

/// The crate promises: "After an ingest, every path of the commit resolves
/// through the tree store ... and the blob store returns the bytes", and
/// "an ingest that fails or is killed leaves no tree record without its
/// content, and the next one continues". Ingest takes a tree record's
/// presence in an index as proof that everything below it is readable. It
/// never looks, so after damage in the store a second ingest of the same
/// commit reports success and repairs nothing, although the source
/// repository holds every object and hr-store documents re-insertion as
/// the repair.
///
/// Review finding (repaired): every open now looks for damage, and a
/// store that lost data walks its commits in full until its owner calls
/// it repaired, so the second ingest puts back what the damage took.
#[test]
fn ingest_repairs_a_damaged_store_instead_of_reporting_success_over_it() {
    let repo = Repo::bare("no-repair");
    let tree = mktree(
        &repo,
        &dir_of(vec![
            (b"a.txt", leaf(&repo, "100644", b"content of a\n")),
            (b"dir", Node::Dir(dir_of(vec![(b"b.txt", leaf(&repo, "100644", b"content of b\n"))]))),
        ]),
    );
    let commit = repo.commit(&tree, &[], "c");
    let mut failures = Vec::new();

    for damage in ["a blob segment's trailer", "a tree record"] {
        let tmp = Tmp::new("no-repair-store");
        let root = tmp.0.join("store");
        {
            let source = SourceRepo::open(&repo.dir).unwrap();
            let store = IngestStore::open(&root, LfsPolicy::Pointer).unwrap();
            Ingester::new(&source, &store, IngestOptions::default())
                .ingest_commit(&commit)
                .unwrap();
            assert_commit_equals_git(&repo, &store, &commit);
        }
        // One flipped bit on disk while the store is closed.
        let (dir, extension) =
            if damage.starts_with("a blob") { ("blobs", "seg") } else { ("trees", "run") };
        let file = std::fs::read_dir(root.join(dir))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|e| e == extension))
            .unwrap();
        let mut bytes = std::fs::read(&file).unwrap();
        let at = bytes.len() - 20;
        bytes[at] ^= 0x01;
        std::fs::write(&file, bytes).unwrap();

        let source = SourceRepo::open(&repo.dir).unwrap();
        let store = IngestStore::open(&root, LfsPolicy::Pointer).unwrap();
        let mut ingester = Ingester::new(&source, &store, IngestOptions::default());
        let second = ingester.ingest_commit(&commit);
        let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_commit_equals_git(&repo, &store, &commit);
        }));
        if let (Ok(stats), Err(_)) = (&second, &served) {
            failures.push(format!(
                "{damage}: ingest_commit returned Ok (trees inserted {}, blobs inserted {}) and the store still cannot serve the commit",
                stats.trees_inserted, stats.blobs_inserted
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
