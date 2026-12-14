//! Independent review harness (correctness and durability lens).
//!
//! Shares no helper with the builder's tests. Trees are built with stock
//! `git mktree` in a bare repository, the writer is driven from
//! `git ls-tree -r -t -z`, and the native bytes are compared with what
//! `git read-tree` writes. The reader is then fed mutated index files.
//!
//! `REVIEW_FUZZ_SECONDS` sets how long the mutational loop runs (default 15).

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
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use hr_core::{Mode, Oid};
use hr_index::{Index, IndexWriter, Tail, Trailer, WriteVersion, ZERO_STAT};

struct Tmp(PathBuf);

impl Tmp {
    fn new(label: &str) -> Tmp {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("hr-index-review-{}-{n}-{label}", std::process::id()));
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

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n as u64)).unwrap()
    }
}

struct Repo {
    tmp: Tmp,
}

impl Repo {
    fn new(label: &str) -> Repo {
        let repo = Repo { tmp: Tmp::new(label) };
        repo.git(&[], &["init", "--quiet", "--bare", "repo.git"], b"");
        repo
    }

    fn dir(&self) -> PathBuf {
        self.tmp.0.join("repo.git")
    }

    /// Git with the hermetic environment and the pinned settings, and no
    /// repository named yet.
    fn base_command(&self, env: &[(&str, &Path)]) -> Command {
        let mut command = Command::new("git");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.tmp.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .env("GIT_AUTHOR_NAME", "Review")
            .env("GIT_AUTHOR_EMAIL", "review@hyperrepo.invalid")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_NAME", "Review")
            .env("GIT_COMMITTER_EMAIL", "review@hyperrepo.invalid")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000");
        for (key, value) in env {
            command.env(key, value);
        }
        // Host-dependent path rules off: the same names everywhere.
        command.args([
            "-c",
            "core.protectHFS=false",
            "-c",
            "core.protectNTFS=false",
            "-c",
            "core.ignoreCase=false",
            "-c",
            "core.precomposeUnicode=false",
        ]);
        command
    }

    fn command(&self, env: &[(&str, &Path)], args: &[&str]) -> Command {
        let mut command = self.base_command(env);
        if args.first() != Some(&"init") {
            command.arg("--git-dir").arg(self.dir());
        } else {
            command.current_dir(&self.tmp.0);
        }
        command.args(args);
        command
    }

    fn try_git(
        &self,
        env: &[(&str, &Path)],
        args: &[&str],
        stdin: &[u8],
    ) -> Result<Vec<u8>, String> {
        let mut child = self
            .command(env, args)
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

    fn git(&self, env: &[(&str, &Path)], args: &[&str], stdin: &[u8]) -> Vec<u8> {
        self.try_git(env, args, stdin).unwrap()
    }

    fn oid(&self, env: &[(&str, &Path)], args: &[&str], stdin: &[u8]) -> Oid {
        String::from_utf8(self.git(env, args, stdin)).unwrap().trim().parse().unwrap()
    }
}

/// A tree description. Raw modes are what goes into the git tree object.
enum Node {
    Dir(BTreeMap<Vec<u8>, Node>),
    Leaf { raw_mode: &'static str, oid: Oid },
}

fn dir() -> BTreeMap<Vec<u8>, Node> {
    BTreeMap::new()
}

/// Writes the tree with `git mktree` (which sorts the entries itself) and
/// returns its oid.
fn mktree(repo: &Repo, entries: &BTreeMap<Vec<u8>, Node>) -> Oid {
    let mut input = Vec::new();
    for (name, node) in entries {
        let (mode, kind, oid) = match node {
            Node::Dir(children) => ("40000", "tree", mktree(repo, children)),
            Node::Leaf { raw_mode, oid } => {
                (*raw_mode, if *raw_mode == "160000" { "commit" } else { "blob" }, *oid)
            }
        };
        input.extend_from_slice(format!("{mode} {kind} {oid}\t").as_bytes());
        input.extend_from_slice(name);
        input.push(0);
    }
    repo.oid(&[], &["mktree", "-z", "--missing"], &input)
}

/// Drives the writer from `git ls-tree -r -t -z`: a depth-first listing in
/// tree order with every directory shown before its content.
fn native(repo: &Repo, commit: &Oid, tail: &Tail<'_>) -> Vec<u8> {
    let root = repo.oid(&[], &["rev-parse", &format!("{commit}^{{tree}}")], b"");
    let listing =
        repo.git(&[], &["ls-tree", "-r", "-t", "-z", "--full-tree", &commit.to_string()], b"");
    let mut writer = IndexWriter::new();
    let mut session = writer.begin(WriteVersion::V4, &root);
    // Paths of the directories that are open, each with a trailing slash.
    let mut open: Vec<Vec<u8>> = Vec::new();
    for line in listing.split(|&b| b == 0).filter(|line| !line.is_empty()) {
        let tab = line.iter().position(|&b| b == b'\t').unwrap();
        let mut head = line[..tab].split(|&b| b == b' ');
        let raw_mode =
            u32::from_str_radix(std::str::from_utf8(head.next().unwrap()).unwrap(), 8).unwrap();
        let kind = head.next().unwrap();
        let oid: Oid = std::str::from_utf8(head.next().unwrap()).unwrap().parse().unwrap();
        let path = &line[tab + 1..];
        while let Some(top) = open.last() {
            if path.starts_with(top) {
                break;
            }
            session.leave_tree().unwrap();
            open.pop();
        }
        let name = &path[open.last().map_or(0, Vec::len)..];
        if kind == b"tree" {
            session.enter_tree(name, &oid).unwrap_or_else(|e| panic!("enter_tree {name:?}: {e}"));
            let mut with_slash = path.to_vec();
            with_slash.push(b'/');
            open.push(with_slash);
        } else {
            let mode = Mode::canonicalize(raw_mode).unwrap();
            session
                .entry(name, mode, &oid, &ZERO_STAT)
                .unwrap_or_else(|e| panic!("entry {:?}: {e}", String::from_utf8_lossy(path)));
        }
    }
    for _ in open {
        session.leave_tree().unwrap();
    }
    session.finish(tail).unwrap().to_vec()
}

fn git_index(repo: &Repo, commit: &Oid, version: &str, skip_hash: bool) -> Vec<u8> {
    let version = format!("index.version={version}");
    let skip = format!("index.skipHash={skip_hash}");
    git_index_with(repo, commit, &[&version, &skip])
}

/// The index `git read-tree` writes for the commit under the settings.
fn git_index_with(repo: &Repo, commit: &Oid, settings: &[&str]) -> Vec<u8> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let path = repo.tmp.0.join(format!("git-index-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    let commit = commit.to_string();
    let mut args = Vec::new();
    for setting in settings {
        args.extend_from_slice(&["-c", setting]);
    }
    args.extend_from_slice(&["read-tree", &commit]);
    repo.git(&[("GIT_INDEX_FILE", &path)], &args, b"");
    std::fs::read(&path).unwrap()
}

/// The entries of an index as `git ls-files -s -z` prints them.
fn listing_of(index: &Index<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut entries = index.entries();
    while let Some(entry) = entries.next() {
        out.extend_from_slice(
            format!("{:06o} {} {}\t", entry.mode.as_u32(), entry.oid, entry.flags.stage).as_bytes(),
        );
        out.extend_from_slice(entry.path);
        out.push(0);
    }
    out
}

fn first_difference(a: &[u8], b: &[u8]) -> String {
    let at = a.iter().zip(b).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
    format!("lengths {} and {}, first difference at byte {at}", a.len(), b.len())
}

/// Builds the commit, compares the native index with git's with both
/// trailers, has the reader read git's default format, and has stock git
/// use the native file.
fn check_commit(repo: &Repo, label: &str, root: &BTreeMap<Vec<u8>, Node>) -> Vec<u8> {
    let tree = mktree(repo, root);
    let commit = repo.oid(&[], &["commit-tree", "-m", label, &tree.to_string()], b"");
    let mut v4 = Vec::new();
    for (trailer, skip) in [(Trailer::Sha1, false), (Trailer::Zero, true)] {
        let ours = native(repo, &commit, &Tail::plain(trailer));
        let theirs = git_index(repo, &commit, "4", skip);
        assert!(
            ours == theirs,
            "{label}: skipHash {skip}: native index differs from git read-tree: {}",
            first_difference(&ours, &theirs)
        );
        // The reader takes what the writer made, and sees the same entries.
        let parsed = Index::parse(&ours).unwrap_or_else(|e| panic!("{label}: reader refuses: {e}"));
        parsed.check_cache_tree().unwrap();
        if v4.is_empty() {
            v4 = ours;
        }
    }
    // Version 2, git's default, which the writer does not write: the
    // reader finds in git's file the entries of the native one.
    let theirs = git_index(repo, &commit, "2", false);
    let parsed = Index::parse(&theirs).unwrap_or_else(|e| panic!("{label}: reader refuses: {e}"));
    assert_eq!(parsed.version(), hr_index::Version::V2, "{label}");
    parsed.check_cache_tree().unwrap();
    assert!(
        listing_of(&parsed) == listing_of(&Index::parse(&v4).unwrap()),
        "{label}: the reader lists other entries from git's version 2 index"
    );

    // Stock git on the native file: same listing as from its own index,
    // the commit's tree from write-tree, and a clean fsck of its SHA-1
    // trailer (`the_fsck_step_refuses_a_wrong_trailer` checks that step).
    let native_path = repo.tmp.0.join("native-index");
    std::fs::write(&native_path, &v4).unwrap();
    let own_path = repo.tmp.0.join("own-index");
    repo.git(&[("GIT_INDEX_FILE", &own_path)], &["read-tree", &commit.to_string()], b"");
    let listing =
        |path: &Path| repo.git(&[("GIT_INDEX_FILE", path)], &["ls-files", "-s", "-z"], b"");
    assert!(listing(&native_path) == listing(&own_path), "{label}: ls-files -s differs");
    assert_eq!(
        repo.oid(&[("GIT_INDEX_FILE", &native_path)], &["write-tree"], b""),
        tree,
        "{label}"
    );
    assert!(std::fs::read(&native_path).unwrap() == v4, "{label}: git rewrote the native index");
    fsck_index(repo, &v4).unwrap_or_else(|error| panic!("{label}: git fsck: {error}"));
    let diff = repo.git(
        &[("GIT_INDEX_FILE", &native_path)],
        &["diff-index", "--cached", "--name-only", &commit.to_string()],
        b"",
    );
    assert!(diff.is_empty(), "{label}: git sees staged changes on the native index");
    v4
}

/// Has stock git verify the trailer of an index file.
///
/// `git fsck` checks the index of a work tree of the repository it runs
/// in: the file `index` in the git directory. It does not read the file
/// `GIT_INDEX_FILE` names, and a bare repository has no index to check.
/// So the file is installed as the index of a second repository, with a
/// work tree, that borrows the objects of the first.
fn fsck_index(repo: &Repo, index: &[u8]) -> Result<(), String> {
    let work = repo.tmp.0.join("fsck-work");
    if !work.exists() {
        repo.git(&[], &["init", "--quiet", "fsck-work"], b"");
        let objects = format!("{}\n", repo.dir().join("objects").display());
        std::fs::write(work.join(".git/objects/info/alternates"), objects).unwrap();
    }
    std::fs::write(work.join(".git/index"), index).unwrap();
    let output = repo
        .base_command(&[])
        .current_dir(&work)
        .args(["fsck", "--no-dangling", "--no-progress"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

/// Check the checker: the fsck step of `check_commit` fails on an index
/// whose trailer is not the SHA-1 of its content.
#[test]
fn the_fsck_step_refuses_a_wrong_trailer() {
    let repo = Repo::new("fsck");
    let b = blobs(&repo);
    let mut sub = dir();
    sub.insert(b"inner".to_vec(), file(&b));
    let mut root = dir();
    root.insert(b"file".to_vec(), file(&b));
    root.insert(b"sub".to_vec(), Node::Dir(sub));
    let good = check_commit(&repo, "fsck", &root);
    assert_eq!(Index::parse(&good).unwrap().checksum(), hr_index::Checksum::Sha1);
    fsck_index(&repo, &good).unwrap();

    // The trailer one bit off.
    let mut bad = good.clone();
    let last = bad.len() - 1;
    bad[last] ^= 1;
    let error =
        fsck_index(&repo, &bad).expect_err("git fsck accepted a trailer that is one bit off");
    assert!(error.contains("bad index file sha1 signature"), "{error}");
    // One byte of the first entry's stat words changed under the old trailer.
    let mut bad = good.clone();
    bad[20] ^= 1;
    let error = fsck_index(&repo, &bad).expect_err("git fsck accepted a changed entry");
    assert!(error.contains("bad index file sha1 signature"), "{error}");
}

struct Blobs {
    regular: Oid,
    script: Oid,
    link: Oid,
    commit: Oid,
}

fn blobs(repo: &Repo) -> Blobs {
    Blobs {
        regular: repo.oid(&[], &["hash-object", "-w", "--stdin"], b"content\n"),
        script: repo.oid(&[], &["hash-object", "-w", "--stdin"], b"#!/bin/sh\n"),
        link: repo.oid(&[], &["hash-object", "-w", "--stdin"], b"target"),
        commit: "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
    }
}

fn file(b: &Blobs) -> Node {
    Node::Leaf { raw_mode: "100644", oid: b.regular }
}

#[test]
fn names_that_sort_around_the_slash_match_git() {
    let repo = Repo::new("slash");
    let b = blobs(&repo);
    let mut root = dir();
    // A directory `a` and every neighbour of `a/` in byte order.
    for suffix in [
        &b"-"[..],
        b".",
        b".b",
        b"0",
        b"\x01",
        b" ",
        b"\x7f",
        b"\x80",
        b"\xff",
        b"/"[..0].as_ref(),
        b"+",
        b",",
        b"!",
    ] {
        if suffix.is_empty() {
            continue;
        }
        for stem in [&b"a"[..], b"b", b"a.b", b"a\xff"] {
            let mut name = stem.to_vec();
            name.extend_from_slice(suffix);
            root.insert(name, file(&b));
        }
    }
    for stem in [&b"a"[..], b"b", b"a.b", b"a\xff", b"a-", b"a0"] {
        let mut inner = dir();
        inner.insert(b"a".to_vec(), file(&b));
        inner.insert(b"a.".to_vec(), file(&b));
        inner.insert(b"a0".to_vec(), file(&b));
        let mut deeper = dir();
        deeper.insert(b"x".to_vec(), file(&b));
        deeper.insert(b"x-".to_vec(), Node::Leaf { raw_mode: "100755", oid: b.script });
        inner.insert(b"a-".to_vec(), Node::Dir(deeper));
        // `a0` is a file above; the directory of that stem gets a `.d` twin.
        let mut name = stem.to_vec();
        if root.contains_key(&name) {
            name.extend_from_slice(b".d");
        }
        root.insert(name, Node::Dir(inner));
    }
    root.insert(b"A".to_vec(), file(&b));
    check_commit(&repo, "slash neighbours", &root);
}

#[test]
fn a_file_named_like_a_directory_prefix_matches_git() {
    let repo = Repo::new("prefix");
    let b = blobs(&repo);
    let mut root = dir();
    let sub = |names: &[&[u8]]| {
        let mut d = dir();
        for name in names {
            d.insert(name.to_vec(), file(&b));
        }
        Node::Dir(d)
    };
    root.insert(b"foo".to_vec(), file(&b));
    root.insert(b"foo.d".to_vec(), sub(&[b"foo", b"foo.d"]));
    root.insert(b"foo-bar".to_vec(), sub(&[b"foo"]));
    root.insert(b"foo0".to_vec(), file(&b));
    root.insert(b"foo.".to_vec(), file(&b));
    root.insert(b"bar".to_vec(), sub(&[b"bar", b"bar.txt", b"bar-"]));
    root.insert(b"bar.txt".to_vec(), file(&b));
    root.insert(b"bar-".to_vec(), file(&b));
    root.insert(b"bar0".to_vec(), sub(&[b"0"]));
    root.insert(b"ba".to_vec(), file(&b));
    root.insert(b"b".to_vec(), sub(&[b"ar", b"a", b"ar0"]));
    check_commit(&repo, "directory prefixes", &root);
}

#[test]
fn unusual_modes_and_bytes_match_git() {
    let repo = Repo::new("modes");
    let b = blobs(&repo);
    let mut root = dir();
    root.insert(b"regular".to_vec(), file(&b));
    root.insert(b"group-writable".to_vec(), Node::Leaf { raw_mode: "100664", oid: b.regular });
    root.insert(b"private".to_vec(), Node::Leaf { raw_mode: "100600", oid: b.regular });
    root.insert(b"exec".to_vec(), Node::Leaf { raw_mode: "100755", oid: b.script });
    root.insert(b"exec-odd".to_vec(), Node::Leaf { raw_mode: "100775", oid: b.script });
    root.insert(b"link".to_vec(), Node::Leaf { raw_mode: "120000", oid: b.link });
    root.insert(b"module".to_vec(), Node::Leaf { raw_mode: "160000", oid: b.commit });
    root.insert(b"module.d".to_vec(), Node::Leaf { raw_mode: "160000", oid: b.commit });
    let mut odd = dir();
    for name in [
        &b"\x80\x81\xfe\xff"[..],
        b"caf\xc3\xa9",
        b"cafe\xcc\x81",
        b"tab\there",
        b"new\nline",
        b"quote\"back\\slash",
        b"-dash",
        b" lead",
        b"trail ",
        b"\x01",
        b"...",
        b"..a",
        b"a..",
        b"CON",
        b"Readme",
        b"README",
    ] {
        odd.insert(name.to_vec(), file(&b));
    }
    odd.insert(b"empty".to_vec(), Node::Dir(dir()));
    odd.insert(b"module".to_vec(), Node::Leaf { raw_mode: "160000", oid: b.commit });
    root.insert(b"odd\xff".to_vec(), Node::Dir(odd));
    root.insert(b"empty".to_vec(), Node::Dir(dir()));
    check_commit(&repo, "modes and bytes", &root);
}

#[test]
fn very_long_paths_match_git() {
    let repo = Repo::new("long");
    let b = blobs(&repo);
    // Four components of 1,000 bytes: a path of more than 4,000 bytes, with
    // neighbours that share long prefixes and none.
    let mut level = dir();
    level.insert(b"leaf".to_vec(), file(&b));
    level.insert(vec![b'z'; 1000], file(&b));
    for depth in 0..4u8 {
        let mut up = dir();
        up.insert(vec![b'a' + depth; 1000], Node::Dir(level));
        let mut near = vec![b'a' + depth; 999];
        near.push(b'-');
        up.insert(near, file(&b));
        up.insert(b"~".to_vec(), file(&b));
        level = up;
    }
    let mut root = level;
    // Two components of 20,000 bytes: the version 4 strip count needs
    // three bytes when the next entry shares nothing with this path.
    let mut inner = dir();
    inner.insert(vec![b'q'; 20_000], file(&b));
    inner.insert(vec![b'r'; 4095], file(&b));
    inner.insert(vec![b'r'; 4096], file(&b));
    inner.insert(vec![b'r'; 4094], file(&b));
    root.insert(vec![b'p'; 20_000], Node::Dir(inner));
    root.insert(b"zz".to_vec(), file(&b));
    check_commit(&repo, "long paths", &root);
}

#[test]
fn fifty_thousand_entries_in_one_directory_match_git() {
    let repo = Repo::new("wide");
    let b = blobs(&repo);
    let mut rng = Rng(0x1dea_0001);
    let alphabet: &[u8] = b"-.0aA_ ~\x80\xff";
    let mut wide = dir();
    while wide.len() < 50_000 {
        let len = 1 + rng.below(10);
        let name: Vec<u8> = (0..len).map(|_| alphabet[rng.below(alphabet.len())]).collect();
        if name == b"." || name == b".." || name == b".git" {
            continue;
        }
        let node = match rng.below(50) {
            0 => {
                let mut sub = dir();
                sub.insert(b"inner".to_vec(), file(&b));
                Node::Dir(sub)
            }
            1 => Node::Leaf { raw_mode: "120000", oid: b.link },
            2 => Node::Leaf { raw_mode: "100755", oid: b.script },
            _ => file(&b),
        };
        wide.insert(name, node);
    }
    let mut root = dir();
    root.insert(b"wide".to_vec(), Node::Dir(wide));
    root.insert(b"wide.txt".to_vec(), file(&b));
    check_commit(&repo, "wide directory", &root);
}

fn random_tree(rng: &mut Rng, b: &Blobs, depth: usize) -> BTreeMap<Vec<u8>, Node> {
    let alphabet: &[u8] = b"a-./0\x01\xff";
    let mut out = dir();
    let count = rng.below(12);
    for _ in 0..count {
        let len = 1 + rng.below(3);
        let name: Vec<u8> = (0..len)
            .map(|_| alphabet[rng.below(alphabet.len())])
            .map(|c| if c == b'/' { b'+' } else { c })
            .collect();
        if name == b"." || name == b".." {
            continue;
        }
        let node = match rng.below(8) {
            0 | 1 if depth < 5 => Node::Dir(random_tree(rng, b, depth + 1)),
            2 => Node::Leaf { raw_mode: "160000", oid: b.commit },
            3 => Node::Leaf { raw_mode: "120000", oid: b.link },
            4 => Node::Leaf { raw_mode: "100755", oid: b.script },
            _ => file(b),
        };
        out.insert(name, node);
    }
    out
}

#[test]
fn random_trees_over_a_hostile_alphabet_match_git() {
    let repo = Repo::new("random");
    let b = blobs(&repo);
    let mut rng = Rng(0x1dea_0002);
    for case in 0..60 {
        let root = random_tree(&mut rng, &b, 0);
        check_commit(&repo, &format!("random tree {case}"), &root);
    }
}

// ------------------------------------------------------------------ fuzz

fn sha1_trailer(data: &mut [u8]) {
    use sha1::Digest;
    if data.len() < 20 {
        return;
    }
    let body = data.len() - 20;
    let digest = sha1::Sha1::digest(&data[..body]);
    data[body..].copy_from_slice(&digest);
}

/// Reads everything a parsed index offers. Returns how many items it saw.
fn exercise(data: &[u8]) -> usize {
    let Ok(index) = Index::parse(data) else { return 0 };
    let mut seen = 0usize;
    let mut entries = index.entries();
    while let Some(entry) = entries.next() {
        seen += entry.path.len() + usize::from(entry.flags.stage);
    }
    for extension in index.extensions() {
        seen += extension.data.len();
    }
    if let Some(tree) = index.cache_tree() {
        let mut nodes = tree.nodes();
        while let Some(node) = nodes.next() {
            seen += node.path.len();
        }
    }
    if let Some(fsmonitor) = index.fsmonitor() {
        seen += fsmonitor.token.len() + fsmonitor.dirty.iter().count();
        seen += usize::from(fsmonitor.all_valid());
    }
    let _ = index.check_cache_tree();
    seen + usize::from(index.has_end_of_index_entries()) + index.entry_count() as usize
}

fn mutate(rng: &mut Rng, data: &mut Vec<u8>) {
    if data.is_empty() {
        data.push(0);
    }
    let interesting32: [u32; 10] =
        [0, 1, 2, 3, 4, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, 0xffff_fff0, data.len() as u32];
    let at = rng.below(data.len());
    match rng.below(10) {
        0 | 1 => data[at] ^= 1 << rng.below(8),
        2 => data[at] = [0, 0xff, 0x80, 0x7f, b'/', b'\n', b' '][rng.below(7)],
        3 => {
            let value = interesting32[rng.below(interesting32.len())].to_be_bytes();
            for (i, byte) in value.iter().enumerate() {
                if let Some(slot) = data.get_mut(at + i) {
                    *slot = *byte;
                }
            }
        }
        4 => data.truncate(at),
        5 => {
            let len = rng.below(64).min(data.len() - at);
            data.drain(at..at + len);
        }
        6 => {
            let len = rng.below(64).min(data.len() - at);
            let copy = data[at..at + len].to_vec();
            let to = rng.below(data.len() + 1);
            data.splice(to..to, copy);
        }
        7 => {
            let extra: Vec<u8> = (0..rng.below(16)).map(|_| rng.next().to_le_bytes()[0]).collect();
            data.splice(at..at, extra);
        }
        8 => {
            // Decimal digits and signatures are where the parsers branch.
            let sigs: [&[u8]; 7] =
                [b"TREE", b"FSMN", b"EOIE", b"IEOT", b"link", b"UNTR", b"-1 0\n"];
            let sig = sigs[rng.below(sigs.len())];
            for (i, byte) in sig.iter().enumerate() {
                if let Some(slot) = data.get_mut(at + i) {
                    *slot = *byte;
                }
            }
        }
        _ => {
            if data.len() > 12 {
                data[4..8].copy_from_slice(&[2u32, 3, 4, 5][rng.below(4)].to_be_bytes());
            }
        }
    }
}

/// A mutational loop over index files written by git and by the writer:
/// the reader returns a typed error or a consistent view, never panics,
/// and never takes long over a small file.
#[test]
fn mutated_indexes_never_panic_or_hang() {
    let repo = Repo::new("fuzz");
    let b = blobs(&repo);
    let mut rng = Rng(0x1dea_0003);
    let mut seeds: Vec<Vec<u8>> = Vec::new();
    for case in 0..6 {
        let root = random_tree(&mut rng, &b, 0);
        let tree = mktree(&repo, &root);
        let commit = repo.oid(&[], &["commit-tree", "-m", "seed", &tree.to_string()], b"");
        seeds.push(git_index(&repo, &commit, "2", false));
        seeds.push(git_index(&repo, &commit, "4", true));
        // What git adds on request: blocks of entries with their offset
        // table, and the end-of-index-entries extension.
        let version = if case % 2 == 0 { "index.version=4" } else { "index.version=2" };
        seeds.push(git_index_with(&repo, &commit, &[version, "index.threads=3"]));
        seeds.push(git_index_with(
            &repo,
            &commit,
            &[version, "index.skipHash=true", "index.recordEndOfIndexEntries=true"],
        ));
        // What the writer makes, with and without a token.
        let token =
            Tail { fsmonitor_token: Some(b"review-token:42"), ..Tail::plain(Trailer::Zero) };
        seeds.push(native(&repo, &commit, &token));
        seeds.push(native(&repo, &commit, &Tail::plain(Trailer::Zero)));
    }
    for signature in [&b"IEOT"[..], b"EOIE", b"FSMN", b"TREE"] {
        let found = seeds.iter().any(|seed| seed.windows(4).any(|window| window == signature));
        assert!(found, "no seed has the extension {}", String::from_utf8_lossy(signature));
    }
    for seed in &seeds {
        assert!(exercise(seed) > 0 || Index::parse(seed).is_ok(), "a seed must parse");
    }

    let seconds: u64 =
        std::env::var("REVIEW_FUZZ_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(15);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let (mut runs, mut accepted, mut panics, mut slow) = (0u64, 0u64, Vec::new(), Vec::new());
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    while Instant::now() < deadline {
        for _ in 0..2000 {
            let mut data = seeds[rng.below(seeds.len())].clone();
            for _ in 0..1 + rng.below(4) {
                mutate(&mut rng, &mut data);
            }
            match rng.below(4) {
                0 => {}
                1 => sha1_trailer(&mut data),
                _ => {
                    let len = data.len();
                    if len >= 20 {
                        data[len - 20..].fill(0);
                    }
                }
            }
            let started = Instant::now();
            let outcome = std::panic::catch_unwind(|| exercise(&data));
            let took = started.elapsed();
            runs += 1;
            match outcome {
                Ok(seen) => accepted += u64::from(seen > 0),
                Err(_) => {
                    if panics.len() < 5 {
                        panics.push(data.clone());
                    }
                }
            }
            if took > Duration::from_secs(2) && slow.len() < 5 {
                slow.push((took, data.len()));
            }
        }
    }
    std::panic::set_hook(hook);
    println!("RESULT review.hr_index.fuzz.runs {runs} count seconds={seconds} accepted={accepted}");
    if let Some(first) = panics.first() {
        let path = std::env::temp_dir().join("hr-index-review-panic-input.bin");
        std::fs::write(&path, first).unwrap();
        panic!(
            "{} mutated inputs made the reader panic; first saved to {}",
            panics.len(),
            path.display()
        );
    }
    assert!(slow.is_empty(), "inputs that took over 2 s: {slow:?}");
    assert!(runs > 10_000 && accepted > 100, "runs {runs}, accepted {accepted}");
}

/// Mutants the reader accepts, shown to stock git: where git also reads
/// the file, both must list the same entries. A file the reader accepts
/// and git refuses is counted and printed, not failed: the reader is
/// documented as stricter than git, so the count is expected to be small.
#[test]
fn accepted_mutants_list_the_same_entries_as_git() {
    accepted_mutants("differential", 0x1dea_0004, &[], &[]);
}

/// The same for files git wrote in blocks with an offset table, shown to
/// a stock git that reads the blocks with threads. A mutant whose table
/// no longer fits its entries must not be among the accepted ones: git
/// would list other entries from it.
#[test]
fn accepted_mutants_list_the_same_entries_as_git_with_threads() {
    let threads = ["-c", "index.threads=4"];
    accepted_mutants("differential-threads", 0x1dea_0005, &["index.threads=3"], &threads);
}

/// `write_settings` are added to the settings git writes the seeds with,
/// `read_arguments` go in front of the `ls-files` that reads a mutant.
fn accepted_mutants(label: &str, seed: u64, write_settings: &[&str], read_arguments: &[&str]) {
    let repo = Repo::new(label);
    let b = blobs(&repo);
    let mut rng = Rng(seed);
    let mut seeds = Vec::new();
    while seeds.len() < 8 {
        let root = random_tree(&mut rng, &b, 0);
        let tree = mktree(&repo, &root);
        let commit = repo.oid(&[], &["commit-tree", "-m", "seed", &tree.to_string()], b"");
        for version in ["index.version=2", "index.version=4"] {
            let settings = [&[version, "index.skipHash=false"][..], write_settings].concat();
            let seed = git_index_with(&repo, &commit, &settings);
            // With threads asked for, only files that have blocks.
            if write_settings.is_empty() || seed.windows(4).any(|window| window == b"IEOT") {
                seeds.push(seed);
            }
        }
    }
    let read = |data: &[u8]| Index::parse(data).ok().map(|index| listing_of(&index));
    let path = repo.tmp.0.join("mutant-index");
    let (mut compared, mut git_refused, mut differing) = (0, Vec::new(), Vec::new());
    let mut tried = 0u64;
    while compared + git_refused.len() < 600 && tried < 2_000_000 {
        tried += 1;
        let mut data = seeds[rng.below(seeds.len())].clone();
        // Aim at the entries: that is what the listing shows.
        let limit = data.len();
        let at = 12 + rng.below(limit - 12);
        match rng.below(3) {
            0 => data[at] ^= 1 << rng.below(8),
            1 => data[at] = [0, 0xff, b'/', b'a', b'.', 0x80][rng.below(6)],
            _ => mutate(&mut rng, &mut data),
        }
        sha1_trailer(&mut data);
        let Some(ours) = read(&data) else { continue };
        if data == seeds[0] {
            continue;
        }
        std::fs::write(&path, &data).unwrap();
        let arguments = [read_arguments, &["ls-files", "-s", "-z"][..]].concat();
        match repo.try_git(&[("GIT_INDEX_FILE", &path)], &arguments, b"") {
            Ok(theirs) => {
                compared += 1;
                if theirs != ours && differing.len() < 3 {
                    differing.push(data.clone());
                }
            }
            Err(message) => git_refused.push(message),
        }
    }
    println!(
        "RESULT review.hr_index.{label}.compared {compared} count tried={tried} git_refused={}",
        git_refused.len()
    );
    if let Some(first) = git_refused.first() {
        println!("first file the reader accepts and git refuses: {first}");
    }
    if let Some(first) = differing.first() {
        let saved = std::env::temp_dir().join("hr-index-review-differing-index.bin");
        std::fs::write(&saved, first).unwrap();
        panic!("reader and git list different entries; input saved to {}", saved.display());
    }
    assert!(compared > 200, "{compared}");
}

/// A version 4 entry stores only what its path adds to the path before
/// it, so a small file can hold long paths: here every path is one name
/// or one directory longer than the one before, 200,000 times, in 13 MB.
/// The paths are 20 GB together in the first shape. The reader must take
/// time in proportion to the file, not to the paths; a check of every
/// path from its first byte takes more than ten seconds on each shape.
#[test]
fn growing_paths_are_read_in_time_proportional_to_the_file() {
    let entries = 200_000usize;
    for (shape, grow) in [("one name", &b"a"[..]), ("a chain of directories", b"/a")] {
        let mut bytes = b"DIRC\0\0\0\x04".to_vec();
        bytes.extend_from_slice(&u32::try_from(entries).unwrap().to_be_bytes());
        let mut length = 0usize;
        for at in 0..entries {
            let add = if at == 0 { &b"a"[..] } else { grow };
            length += add.len();
            let mut fixed = [0u8; 62];
            fixed[24..28].copy_from_slice(&0o100_644u32.to_be_bytes());
            let bits = u16::try_from(length.min(0xfff)).unwrap();
            fixed[60..62].copy_from_slice(&bits.to_be_bytes());
            bytes.extend_from_slice(&fixed);
            // Cut nothing from the path before, add, NUL.
            bytes.push(0);
            bytes.extend_from_slice(add);
            bytes.push(0);
        }
        bytes.extend_from_slice(&[0; 20]);

        let started = Instant::now();
        let outcome = Index::parse(&bytes).map(|index| index.entry_count() as usize);
        let took = started.elapsed();
        println!(
            "RESULT review.hr_index.growing_paths.parse {:.1} ms shape={shape:?} entries={entries} file_bytes={} longest_path={length}",
            took.as_secs_f64() * 1e3,
            bytes.len()
        );
        assert_eq!(outcome, Ok(entries), "{shape}");
        assert!(took < Duration::from_secs(2), "{shape}: {took:?} for {} bytes", bytes.len());
    }
}

/// The same statement for paths that keep a long start: 100,000 entries
/// whose paths are 100,000 bytes each and differ in their last six. The
/// reader checks a path from five bytes before its first new byte on, and
/// here the kept part ends inside or right after a name the path check
/// knows (`.git`, `..`), so that a check which looked back less, or one
/// that could not tell `x.git/` from `.git/`, would refuse the short check
/// and read every path from its first byte: 10 GB instead of 7 MB.
#[test]
fn paths_that_keep_a_long_start_are_read_in_time_proportional_to_the_file() {
    let entries = 100_000usize;
    // The end of the part every path keeps, and what follows it in front
    // of the six letters.
    let shapes: [(&str, &[u8], &[u8]); 4] = [
        ("the kept part ends with x.git", b"x.git", b"/"),
        ("the kept part ends with /.git and the name goes on", b"/.git", b"x/"),
        ("the kept part ends with /.. and the name goes on", b"/..", b"x/"),
        ("the kept part ends with a separator", b"/", b""),
    ];
    for (shape, end, glue) in shapes {
        let mut kept = vec![b'p'; 100_000];
        kept.extend_from_slice(end);
        let length = kept.len() + glue.len() + 6;
        let mut bytes = b"DIRC\0\0\0\x04".to_vec();
        bytes.extend_from_slice(&u32::try_from(entries).unwrap().to_be_bytes());
        for at in 0..entries {
            // Six letters that count up, so that the paths are in order.
            let mut name = [b'a'; 6];
            let mut rest = at;
            for letter in name.iter_mut().rev() {
                *letter = b'a' + u8::try_from(rest % 26).unwrap();
                rest /= 26;
            }
            let mut fixed = [0u8; 62];
            fixed[24..28].copy_from_slice(&0o100_644u32.to_be_bytes());
            fixed[60..62].copy_from_slice(&0x0fffu16.to_be_bytes());
            bytes.extend_from_slice(&fixed);
            // The first entry cuts nothing and brings the kept part; every
            // other cuts what follows the kept part and adds it anew.
            if at == 0 {
                bytes.push(0);
                bytes.extend_from_slice(&kept);
            } else {
                bytes.push(u8::try_from(glue.len() + 6).unwrap());
            }
            bytes.extend_from_slice(glue);
            bytes.extend_from_slice(&name);
            bytes.push(0);
        }
        bytes.extend_from_slice(&[0; 20]);

        let started = Instant::now();
        let outcome = Index::parse(&bytes).map(|index| index.entry_count() as usize);
        let took = started.elapsed();
        println!(
            "RESULT review.hr_index.kept_paths.parse {:.1} ms shape={shape:?} entries={entries} file_bytes={} path_bytes_each={length}",
            took.as_secs_f64() * 1e3,
            bytes.len()
        );
        assert_eq!(outcome, Ok(entries), "{shape}");
        assert!(took < Duration::from_secs(2), "{shape}: {took:?} for {} bytes", bytes.len());
    }
}
