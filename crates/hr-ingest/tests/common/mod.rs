//! Shared helpers for the tests that compare ingest with stock git.
//!
//! Every test builds its own repository with the stock `git` binary in
//! its own temporary directory and removes it when it ends, also when it
//! fails. Git runs with an emptied environment and a pinned
//! configuration, fixed identity and dates, so the user's git config,
//! hooks and locale cannot change a result, and every object id is the
//! same on every run.
//!
//! What the tests expect is always taken from git itself (`ls-tree`,
//! `cat-file`, `diff-tree`, `rev-list`), never from the crate under test.

// Not every test binary uses every helper.
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{PoisonError, RwLock};

use hr_core::{ContentId, Mode, Oid, Sha256};
use hr_ingest::{IngestOptions, IngestStats, IngestStore};
use proptest::test_runner::{Config, RngSeed};

/// The seed every property test starts from, so that a run is repeatable
/// (R-TEST-DETERMINISTIC). Set `PROPTEST_RNG_SEED` to explore other cases
/// and `PROPTEST_CASES` to run more of them.
const SEED: u64 = 0x0068_722d_696e_6773;

/// Fixed seed, a stated number of cases (each case runs git several
/// times and syncs store files), and no regression files next to the
/// sources: a failing case is shrunk, printed, and added as an example
/// test by hand.
pub(crate) fn config(cases: u32) -> Config {
    let base = Config::default();
    let rng_seed =
        if base.rng_seed == RngSeed::Random { RngSeed::Fixed(SEED) } else { base.rng_seed };
    let cases = if std::env::var_os("PROPTEST_CASES").is_some() { base.cases } else { cases };
    Config { cases, rng_seed, failure_persistence: None, ..base }
}

/// A directory under the system temp directory, removed on drop.
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(label: &str) -> TempDir {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("hr-ingest-test-{}-{unique}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// A path below the directory (not created).
    pub(crate) fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Best effort: a leftover directory must not turn a pass into a failure.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Options that make tests exercise the threaded paths and several blob
/// batches even on small fixtures.
pub(crate) fn options(threads: usize) -> IngestOptions {
    IngestOptions { threads, ..IngestOptions::default() }
}

/// Held shared for the whole life of every child process a test starts,
/// and exclusively by [`without_children`].
///
/// A store's writer lock is a `flock` on a file descriptor, and a child
/// process holds a copy of every descriptor of this process from its
/// creation until it has executed its program and closed them. So a
/// store that one test thread closes can stay locked for a moment
/// because another test thread is starting git, and a test that closes a
/// store and opens it again at once fails now and then (4 runs in 6
/// before this gate). The moment at which the copy is gone cannot be
/// observed from here, so the gate covers the child until it has exited.
static CHILDREN: RwLock<()> = RwLock::new(());

/// Runs `f` while no child process of this test binary exists. For
/// closing a store and opening it again.
pub(crate) fn without_children<T>(f: impl FnOnce() -> T) -> T {
    let _exclusive = CHILDREN.write().unwrap_or_else(PoisonError::into_inner);
    f()
}

/// The shared side of the gate, for a test that runs a child process
/// itself: hold it until the child has exited.
pub(crate) fn children() -> impl Drop {
    CHILDREN.read().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `command` to its end with `stdin`; returns whether it succeeded,
/// its standard output and its standard error.
fn run(command: &mut Command, stdin: &[u8]) -> (bool, Vec<u8>, String) {
    let _shared = children();
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Standard input is written from another thread: with both pipes
    // larger than a pipe buffer, writing first and reading second would
    // deadlock.
    let mut pipe = child.stdin.take().unwrap();
    let output = std::thread::scope(|scope| {
        scope.spawn(move || {
            // A command that exits early closes the pipe; its exit status
            // then says what went wrong.
            let _ = pipe.write_all(stdin);
        });
        child.wait_with_output().unwrap()
    });
    (output.status.success(), output.stdout, String::from_utf8_lossy(&output.stderr).into_owned())
}

/// Runs git in `dir` with `stdin`; returns whether it succeeded, its
/// standard output and its standard error.
pub(crate) fn git_raw(dir: &Path, args: &[&str], stdin: &[u8]) -> (bool, Vec<u8>, String) {
    let mut command = Command::new("git");
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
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
        .current_dir(dir);
    run(&mut command, stdin)
}

/// Runs git in `dir` with `stdin`, requires success, returns stdout.
pub(crate) fn git(dir: &Path, args: &[&str], stdin: &[u8]) -> Vec<u8> {
    let (ok, stdout, stderr) = git_raw(dir, args, stdin);
    assert!(ok, "git {args:?} failed: {stderr}");
    stdout
}

/// Runs a git command that prints one object id.
pub(crate) fn git_oid(dir: &Path, args: &[&str], stdin: &[u8]) -> Oid {
    String::from_utf8(git(dir, args, stdin)).unwrap().trim().parse().unwrap()
}

/// A repository made by stock git in its own temporary directory.
pub(crate) struct Repo {
    root: TempDir,
}

impl Repo {
    /// An empty, non-bare repository.
    pub(crate) fn init(label: &str) -> Repo {
        let repo = Repo { root: TempDir::new(label) };
        std::fs::create_dir(repo.path()).unwrap();
        repo.git(&["init", "--quiet", "."], b"");
        repo
    }

    /// The work tree root. The git directory is `.git` below it.
    pub(crate) fn path(&self) -> PathBuf {
        self.root.join("repo")
    }

    /// The git directory.
    pub(crate) fn git_dir(&self) -> PathBuf {
        self.path().join(".git")
    }

    /// A path next to the repository, inside the same temporary
    /// directory: for stores and clones.
    pub(crate) fn beside(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub(crate) fn git(&self, args: &[&str], stdin: &[u8]) -> Vec<u8> {
        git(&self.path(), args, stdin)
    }

    pub(crate) fn oid(&self, args: &[&str], stdin: &[u8]) -> Oid {
        git_oid(&self.path(), args, stdin)
    }

    /// The commit a revision names.
    pub(crate) fn rev(&self, rev: &str) -> Oid {
        self.oid(&["rev-parse", "--verify", &format!("{rev}^{{commit}}")], b"")
    }

    /// The root tree of a commit.
    pub(crate) fn tree_of(&self, commit: &Oid) -> Oid {
        self.oid(&["rev-parse", "--verify", &format!("{commit}^{{tree}}")], b"")
    }

    /// The first-parent history of `tip`, oldest first.
    pub(crate) fn first_parents(&self, tip: &str) -> Vec<Oid> {
        let out = self.git(&["rev-list", "--first-parent", "--reverse", tip], b"");
        String::from_utf8(out).unwrap().lines().map(|line| line.parse().unwrap()).collect()
    }

    /// Applies commits to `refs/heads/main` through `git fast-import`,
    /// one process for the whole history, and returns their ids in order.
    /// The first commit continues the branch if it exists.
    pub(crate) fn commit_all(&self, commits: &[Vec<Change>]) -> Vec<Oid> {
        // Without a `from`, fast-import starts a branch it has not seen in
        // this run from nothing, even if the ref exists.
        let (exists, _, _) =
            git_raw(&self.path(), &["rev-parse", "--verify", "--quiet", "refs/heads/main"], b"");
        let mut stream = Vec::new();
        for (index, changes) in commits.iter().enumerate() {
            let message = format!("commit {index}\n");
            stream.extend_from_slice(b"commit refs/heads/main\n");
            stream.extend_from_slice(format!("mark :{}\n", index + 1).as_bytes());
            stream.extend_from_slice(
                b"committer Hyperrepo Test <test@hyperrepo.invalid> 1700000000 +0000\n",
            );
            stream.extend_from_slice(format!("data {}\n{message}", message.len()).as_bytes());
            if index == 0 && exists {
                stream.extend_from_slice(b"from refs/heads/main^0\n");
            }
            for change in changes {
                let path = quote_path(&change.path);
                match &change.op {
                    Op::Write { mode, content } => {
                        stream.extend_from_slice(format!("M {mode:o} inline ").as_bytes());
                        stream.extend_from_slice(&path);
                        stream.extend_from_slice(format!("\ndata {}\n", content.len()).as_bytes());
                        stream.extend_from_slice(content);
                        stream.push(b'\n');
                    }
                    Op::Gitlink(commit) => {
                        stream.extend_from_slice(format!("M 160000 {commit} ").as_bytes());
                        stream.extend_from_slice(&path);
                        stream.push(b'\n');
                    }
                    Op::Delete => {
                        stream.extend_from_slice(b"D ");
                        stream.extend_from_slice(&path);
                        stream.push(b'\n');
                    }
                }
            }
            stream.push(b'\n');
        }
        let marks = self.beside("marks");
        self.git(
            &[
                "fast-import",
                "--quiet",
                "--date-format=raw",
                &format!("--export-marks={}", marks.display()),
            ],
            &stream,
        );
        let text = std::fs::read_to_string(&marks).unwrap();
        std::fs::remove_file(&marks).unwrap();
        let by_mark: BTreeMap<usize, Oid> = text
            .lines()
            .map(|line| {
                let (mark, oid) = line.split_once(' ').unwrap();
                (mark.trim_start_matches(':').parse().unwrap(), oid.parse().unwrap())
            })
            .collect();
        assert_eq!(by_mark.len(), commits.len());
        by_mark.into_values().collect()
    }

    /// One commit on `refs/heads/main`.
    pub(crate) fn commit(&self, changes: Vec<Change>) -> Oid {
        self.commit_all(&[changes])[0]
    }

    /// A commit on top of `parent`, on `main`, that uses the empty tree
    /// without storing it: `shape` 0 adds an empty directory to the
    /// parent's root tree, 1 adds a directory that holds only an empty
    /// directory, and 2 makes the empty tree the root. Stock git reads
    /// all three; none can be made through an index.
    pub(crate) fn commit_with_empty_tree(&self, parent: &Oid, shape: usize) -> Oid {
        const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let empty_entry = |name: &str| format!("40000 tree {EMPTY_TREE}\t{name}\0").into_bytes();
        let listing = self.git(&["ls-tree", "-z", &parent.to_string()], b"");
        // A name no generated path has and no earlier call of this
        // function used: it carries the parent's id. `git mktree` puts
        // the entries in tree order itself.
        let tag = &parent.to_string()[..12];
        let root = match shape {
            0 => [listing, empty_entry(&format!("~empty-{tag}"))].concat(),
            1 => {
                let inner = self.oid(&["mktree", "-z", "--missing"], &empty_entry("inner"));
                let entry = format!("40000 tree {inner}\t~holds-empty-{tag}\0");
                [listing, entry.into_bytes()].concat()
            }
            _ => Vec::new(),
        };
        let tree = self.oid(&["mktree", "-z", "--missing"], &root);
        let commit = self.oid(
            &[
                "commit-tree",
                "-m",
                "uses the empty tree",
                "-p",
                &parent.to_string(),
                &tree.to_string(),
            ],
            b"",
        );
        self.git(&["update-ref", "refs/heads/main", &commit.to_string()], b"");
        commit
    }

    /// Everything `git ls-tree -r -t -l` lists for `commit`.
    pub(crate) fn ls_tree(&self, commit: &Oid) -> Vec<Listed> {
        let out = self.git(&["ls-tree", "-r", "-t", "-l", "-z", &commit.to_string()], b"");
        out.split(|&b| b == 0)
            .filter(|line| !line.is_empty())
            .map(|line| {
                // `<mode> <type> <oid> <size, right aligned>\t<path>`
                let tab = line.iter().position(|&b| b == b'\t').unwrap();
                let head = std::str::from_utf8(&line[..tab]).unwrap();
                let fields: Vec<&str> = head.split_whitespace().collect();
                Listed {
                    mode: Mode::from_u32(u32::from_str_radix(fields[0], 8).unwrap()).unwrap(),
                    oid: fields[2].parse().unwrap(),
                    size: fields[3].parse().ok(),
                    path: line[tab + 1..].to_vec(),
                }
            })
            .collect()
    }

    /// The content of blobs, through one `git cat-file --batch`.
    pub(crate) fn blobs(&self, oids: &[Oid]) -> HashMap<Oid, Vec<u8>> {
        let request: String = oids.iter().map(|oid| format!("{oid}\n")).collect();
        let out = self.git(&["cat-file", "--batch"], request.as_bytes());
        let mut rest = &out[..];
        let mut blobs = HashMap::new();
        for oid in oids {
            // `<oid> blob <size>\n<content>\n`
            let newline = rest.iter().position(|&b| b == b'\n').unwrap();
            let header = std::str::from_utf8(&rest[..newline]).unwrap();
            let fields: Vec<&str> = header.split(' ').collect();
            assert_eq!((fields[0], fields[1]), (oid.to_string().as_str(), "blob"), "{header}");
            let size: usize = fields[2].parse().unwrap();
            let content = &rest[newline + 1..newline + 1 + size];
            blobs.insert(*oid, content.to_vec());
            rest = &rest[newline + 1 + size + 1..];
        }
        assert!(rest.is_empty());
        blobs
    }

    /// Turns every pack into loose objects (`git fast-import` writes a
    /// pack), so that a test can damage or remove single objects.
    pub(crate) fn loosen(&self) {
        let packs = self.git_dir().join("objects/pack");
        let moved = self.beside("loosen");
        std::fs::create_dir(&moved).unwrap();
        for entry in std::fs::read_dir(&packs).unwrap() {
            let entry = entry.unwrap();
            std::fs::rename(entry.path(), moved.join(entry.file_name())).unwrap();
        }
        for entry in std::fs::read_dir(&moved).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "pack") {
                // Objects of a pack that is still in place would be skipped.
                self.git(&["unpack-objects", "-q"], &std::fs::read(&path).unwrap());
            }
        }
        std::fs::remove_dir_all(&moved).unwrap();
    }

    /// The loose object file of `oid`.
    pub(crate) fn loose_path(&self, oid: &Oid) -> PathBuf {
        let hex = oid.to_string();
        self.git_dir().join("objects").join(&hex[..2]).join(&hex[2..])
    }

    /// The git directory and every file and directory below it, each
    /// with its length and modification time: what must be the same
    /// before and after an ingest, which never writes to its source. The
    /// directory itself is in it because git keeps its lock files there
    /// (`index.lock`, `HEAD.lock`): one that was made and removed again
    /// leaves the directory with a new time.
    pub(crate) fn fingerprint(&self) -> BTreeMap<PathBuf, (u64, std::time::SystemTime)> {
        fn visit(dir: &Path, out: &mut BTreeMap<PathBuf, (u64, std::time::SystemTime)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let meta = entry.metadata().unwrap();
                out.insert(entry.path(), (meta.len(), meta.modified().unwrap()));
                if meta.is_dir() {
                    visit(&entry.path(), out);
                }
            }
        }
        let mut out = BTreeMap::new();
        let meta = std::fs::metadata(self.git_dir()).unwrap();
        out.insert(self.git_dir(), (meta.len(), meta.modified().unwrap()));
        visit(&self.git_dir(), &mut out);
        out
    }
}

/// One line of `git ls-tree -r -t -l`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listed {
    /// The mode as git reads it (canonical).
    pub(crate) mode: Mode,
    pub(crate) oid: Oid,
    /// The blob's size; `None` for trees and submodules.
    pub(crate) size: Option<u64>,
    pub(crate) path: Vec<u8>,
}

/// One change of a commit, for [`Repo::commit_all`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    pub(crate) path: Vec<u8>,
    pub(crate) op: Op,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Op {
    /// Create or replace a file or symlink: mode 100644, 100755 or
    /// 120000 and the content (the target, for a symlink).
    Write { mode: u32, content: Vec<u8> },
    /// A submodule entry naming this commit.
    Gitlink(Oid),
    /// Remove a file, or a directory with everything below it.
    Delete,
}

pub(crate) fn write(path: impl AsRef<[u8]>, content: impl AsRef<[u8]>) -> Change {
    write_mode(path, 0o100_644, content)
}

pub(crate) fn write_mode(path: impl AsRef<[u8]>, mode: u32, content: impl AsRef<[u8]>) -> Change {
    Change {
        path: path.as_ref().to_vec(),
        op: Op::Write { mode, content: content.as_ref().to_vec() },
    }
}

pub(crate) fn delete(path: impl AsRef<[u8]>) -> Change {
    Change { path: path.as_ref().to_vec(), op: Op::Delete }
}

/// A path in fast-import's quoted form, which can carry any byte.
fn quote_path(path: &[u8]) -> Vec<u8> {
    let mut quoted = vec![b'"'];
    for &byte in path {
        if byte.is_ascii_alphanumeric() || b"._-/ ".contains(&byte) {
            quoted.push(byte);
        } else {
            quoted.extend_from_slice(format!("\\{byte:03o}").as_bytes());
        }
    }
    quoted.push(b'"');
    quoted
}

/// Deterministic content: `seed` picks the bytes, which are random (not
/// compressible) for every third seed and repetitive text otherwise.
pub(crate) fn content(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    // The seed goes first so that two seeds never give equal content.
    let mut out = format!("{seed}:").into_bytes();
    while out.len() < len {
        if seed.is_multiple_of(3) {
            out.extend_from_slice(&next().to_le_bytes());
        } else {
            out.extend_from_slice(format!("line {} of {seed}\n", next() % 97).as_bytes());
        }
    }
    out.truncate(len.max(1));
    out
}

/// The trees (root included) and the file and symlink blobs of a commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Closure {
    pub(crate) trees: HashSet<Oid>,
    pub(crate) blobs: HashSet<Oid>,
    /// Size of each blob.
    pub(crate) sizes: HashMap<Oid, u64>,
}

impl Closure {
    pub(crate) fn of(repo: &Repo, commit: &Oid) -> Closure {
        let mut closure = Closure::default();
        closure.trees.insert(repo.tree_of(commit));
        for listed in repo.ls_tree(commit) {
            match listed.mode {
                Mode::Tree => {
                    closure.trees.insert(listed.oid);
                }
                Mode::Gitlink => {}
                Mode::Regular | Mode::Executable | Mode::Symlink => {
                    closure.blobs.insert(listed.oid);
                    closure.sizes.insert(listed.oid, listed.size.unwrap());
                }
            }
        }
        closure
    }

    /// Adds everything of `other`.
    pub(crate) fn extend(&mut self, other: &Closure) {
        self.trees.extend(&other.trees);
        self.blobs.extend(&other.blobs);
        self.sizes.extend(&other.sizes);
    }

    /// What `self` has and `held` has not.
    pub(crate) fn minus(&self, held: &Closure) -> Closure {
        let blobs: HashSet<Oid> = self.blobs.difference(&held.blobs).copied().collect();
        Closure {
            trees: self.trees.difference(&held.trees).copied().collect(),
            sizes: blobs.iter().map(|oid| (*oid, self.sizes[oid])).collect(),
            blobs,
        }
    }

    pub(crate) fn blob_bytes(&self) -> u64 {
        self.blobs.iter().map(|oid| self.sizes[oid]).sum()
    }
}

/// Checks the counters of an ingest (policy `Pointer`) against what git
/// says was new: every new tree read and inserted once, every new blob
/// sized, read and inserted once, and nothing else touched.
pub(crate) fn assert_reads_equal(stats: &IngestStats, new: &Closure, context: &str) {
    assert_eq!(stats.trees_read, new.trees.len() as u64, "trees read, {context}");
    assert_eq!(stats.trees_inserted, new.trees.len() as u64, "trees inserted, {context}");
    assert_eq!(stats.blob_headers_read, new.blobs.len() as u64, "blob headers read, {context}");
    assert_eq!(stats.blobs_read, new.blobs.len() as u64, "blobs read, {context}");
    assert_eq!(stats.blobs_inserted, new.blobs.len() as u64, "blobs inserted, {context}");
    assert_eq!(stats.blob_bytes, new.blob_bytes(), "blob bytes, {context}");
    assert_eq!(stats.objects_read(), (new.trees.len() + new.blobs.len()) as u64, "{context}");
    assert_eq!(
        (
            stats.lfs_attribute_queries,
            stats.lfs_probes,
            stats.lfs_pointers,
            stats.lfs_objects_read,
            stats.lfs_objects_inserted
        ),
        (0, 0, 0, 0, 0),
        "no LFS work under the pointer policy, {context}"
    );
}

/// What a resolved LFS pointer must look like in the store: the id and
/// the content its pointer blob names.
pub(crate) type Resolved = HashMap<Oid, (Sha256, Vec<u8>)>;

/// Compares the store with git for `commit`, path by path: every path
/// `git ls-tree -r -t` lists must resolve through the tree store, name by
/// name from the root tree, to the mode and object id git has and to the
/// size of its content; the blob store must return the bytes
/// `git cat-file` prints; and every tree record must hold exactly the
/// entries git lists for that directory.
///
/// `resolved` maps pointer blobs that must be shown as their LFS content
/// (policy `Resolve`); every other file must be shown as its git blob.
/// Returns every difference found, as text.
pub(crate) fn compare_with_git(
    store: &IngestStore,
    repo: &Repo,
    commit: &Oid,
    resolved: &Resolved,
) -> Vec<String> {
    let mut differences = Vec::new();
    let listing = repo.ls_tree(commit);
    let root = repo.tree_of(commit);
    let trees = store.trees().snapshot();
    let blobs = store.blobs().snapshot();
    let blob_oids: Vec<Oid> = {
        let unique: HashSet<Oid> = listing
            .iter()
            .filter(|l| !matches!(l.mode, Mode::Tree | Mode::Gitlink))
            .map(|l| l.oid)
            .collect();
        unique.into_iter().collect()
    };
    let git_content = repo.blobs(&blob_oids);

    // How many entries git lists directly in each directory.
    let mut children: HashMap<Vec<u8>, usize> = HashMap::from([(Vec::new(), 0)]);
    let mut tree_at: HashMap<Vec<u8>, Oid> = HashMap::from([(Vec::new(), root)]);
    for listed in &listing {
        let parent = match listed.path.iter().rposition(|&b| b == b'/') {
            Some(slash) => listed.path[..slash].to_vec(),
            None => Vec::new(),
        };
        *children.entry(parent).or_default() += 1;
        if listed.mode == Mode::Tree {
            children.entry(listed.path.clone()).or_default();
            tree_at.insert(listed.path.clone(), listed.oid);
        }
    }
    for (path, oid) in &tree_at {
        let shown = String::from_utf8_lossy(path);
        match trees.get(oid) {
            Ok(view) => {
                if view.len() != children[path] {
                    differences.push(format!(
                        "tree {shown:?}: {} entries stored, git lists {}",
                        view.len(),
                        children[path]
                    ));
                }
                if let Err(error) = view.verify_git_hash() {
                    differences.push(format!("tree {shown:?}: {error}"));
                }
            }
            Err(error) => differences.push(format!("tree {shown:?}: {error}")),
        }
    }

    let mut out = Vec::new();
    for listed in &listing {
        let shown = String::from_utf8_lossy(&listed.path).into_owned();
        // Resolve the path the way a mount does: one lookup per name.
        let mut tree = root;
        let mut entry = None;
        let mut names = listed.path.split(|&b| b == b'/').peekable();
        while let Some(name) = names.next() {
            match trees.lookup(&tree, name) {
                Ok(Some(found)) => {
                    if names.peek().is_some() {
                        tree = *found.oid();
                    } else {
                        entry = Some(found);
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    differences.push(format!("{shown:?}: lookup failed: {error}"));
                    break;
                }
            }
        }
        let Some(entry) = entry else {
            differences.push(format!("{shown:?}: not found in the store"));
            continue;
        };
        if entry.mode() != listed.mode {
            differences.push(format!(
                "{shown:?}: mode {:?}, git has {:?}",
                entry.mode(),
                listed.mode
            ));
        }
        if *entry.oid() != listed.oid {
            differences.push(format!("{shown:?}: oid {}, git has {}", entry.oid(), listed.oid));
        }
        if matches!(listed.mode, Mode::Tree | Mode::Gitlink) {
            if entry.size() != 0 || entry.lfs().is_some() {
                differences.push(format!("{shown:?}: a directory with a size or an LFS id"));
            }
            continue;
        }
        let git_blob = &git_content[&listed.oid];
        // The blob store holds the git blob, pointer or not.
        match blobs.get(&ContentId::Blob(listed.oid), &mut out) {
            Ok(()) if out == *git_blob => {}
            Ok(()) => differences.push(format!("{shown:?}: stored blob differs from git's")),
            Err(error) => differences.push(format!("{shown:?}: blob: {error}")),
        }
        let expected = match resolved.get(&listed.oid) {
            Some((sha256, real)) if listed.mode != Mode::Symlink => (Some(*sha256), real),
            _ => (None, git_blob),
        };
        if entry.lfs().copied() != expected.0 {
            differences.push(format!(
                "{shown:?}: LFS id {:?}, expected {:?}",
                entry.lfs(),
                expected.0
            ));
        }
        if entry.size() != expected.1.len() as u64 {
            differences.push(format!(
                "{shown:?}: size {}, expected {}",
                entry.size(),
                expected.1.len()
            ));
        }
        // What a mount reads for the file: the content its entry names.
        match entry.content_id() {
            Some(id) => match blobs.get(&id, &mut out) {
                Ok(()) if out == *expected.1 => {}
                Ok(()) => differences.push(format!("{shown:?}: content differs")),
                Err(error) => differences.push(format!("{shown:?}: content: {error}")),
            },
            None => differences.push(format!("{shown:?}: a file without a content id")),
        }
    }
    differences
}

/// [`compare_with_git`] under the pointer policy, required to find
/// nothing.
pub(crate) fn assert_store_equals_git(store: &IngestStore, repo: &Repo, commit: &Oid) {
    let differences = compare_with_git(store, repo, commit, &Resolved::new());
    assert!(
        differences.is_empty(),
        "store differs from git at {commit}:\n{}",
        differences.join("\n")
    );
}

/// The names and lengths of every file below a store: equal before and
/// after means nothing was written.
pub(crate) fn store_files(root: &Path) -> BTreeMap<PathBuf, u64> {
    fn visit(dir: &Path, out: &mut BTreeMap<PathBuf, u64>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                visit(&entry.path(), out);
            } else {
                out.insert(entry.path(), meta.len());
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(root, &mut out);
    out
}
