//! Shared helpers for the tests that compare hr-index with stock git.
//!
//! Every test makes its own repository in its own temporary directory and
//! removes it when it ends, also when it fails. Git runs with an emptied
//! environment and a pinned configuration, so the user's git config, hooks
//! and locale cannot change a result.

// Not every test binary uses every helper.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use hr_core::{IndexStat, Mode, Oid};
use hr_index::{
    Checksum, EXT_CACHE_TREE, EXT_FSMONITOR, EntryFlags, Index, IndexWriter, Session, Tail,
    Trailer, Version, WriteError, WriteVersion,
};
use proptest::test_runner::{Config, RngSeed};

/// The seed the git comparisons start from. Set `PROPTEST_RNG_SEED` to
/// explore other cases and `PROPTEST_CASES` to run more of them.
const SEED: u64 = 0x6872_2d69_6478;

/// Fixed seed and a stated number of cases; no regression files next to
/// the sources.
pub(crate) fn proptest_config(cases: u32) -> Config {
    let base = Config::default();
    let rng_seed =
        if base.rng_seed == RngSeed::Random { RngSeed::Fixed(SEED) } else { base.rng_seed };
    // `PROPTEST_CASES` raises the count; the default of 256 does not.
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
            .join(format!("hr-index-test-{}-{unique}-{label}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        // The canonical form, because git prints and compares real paths.
        TempDir { path: path.canonicalize().unwrap() }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Best effort: a leftover directory must not turn a pass into a failure.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A repository made by stock git, with a hermetic environment. The work
/// tree is `<root>/work`; `<root>` itself holds scratch files.
pub(crate) struct Repo {
    root: TempDir,
}

impl Repo {
    pub(crate) fn init(label: &str) -> Repo {
        let repo = Repo { root: TempDir::new(label) };
        std::fs::create_dir(repo.work()).unwrap();
        repo.git(&["init", "--quiet", "."], b"");
        repo
    }

    /// The work tree.
    pub(crate) fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    /// A path for a scratch file outside the work tree.
    pub(crate) fn scratch(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// The index file of the work tree.
    pub(crate) fn index_path(&self) -> PathBuf {
        self.work().join(".git/index")
    }

    /// Runs git in the work tree with extra environment variables and
    /// `stdin`, and returns its output whatever the exit status.
    pub(crate) fn git_output(&self, env: &[(&str, &Path)], args: &[&str], stdin: &[u8]) -> Output {
        // Path rules that depend on the host file system would make the
        // same test accept different names on macOS and Linux.
        let names = ["-c", "core.protectHFS=false", "-c", "core.protectNTFS=false"];
        self.run(&names, env, args, stdin)
    }

    /// [`Repo::git_output`] with git's own name rules: `core.protectHFS`
    /// and `core.protectNTFS` are left at the defaults of the platform.
    /// For the tests that ask which names stock git refuses.
    pub(crate) fn git_output_with_stock_name_rules(
        &self,
        env: &[(&str, &Path)],
        args: &[&str],
        stdin: &[u8],
    ) -> Output {
        self.run(&[], env, args, stdin)
    }

    fn run(&self, names: &[&str], env: &[(&str, &Path)], args: &[&str], stdin: &[u8]) -> Output {
        let mut command = Command::new("git");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.path())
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
            .env("GIT_COMMITTER_DATE", "1700000000 +0000");
        for (name, value) in env {
            command.env(name, value);
        }
        let mut child = command
            .args(names)
            .args(["-c", "core.ignoreCase=false", "-c", "core.precomposeUnicode=false"])
            .args(["-c", "init.defaultBranch=main", "-c", "gc.auto=0"])
            .args(args)
            .current_dir(self.work())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Git reads all of stdin before it prints anything for the commands
        // used here, so writing first cannot deadlock.
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        child.wait_with_output().unwrap()
    }

    /// Runs git with extra environment variables, requires success and
    /// returns its standard output.
    pub(crate) fn git_env(&self, env: &[(&str, &Path)], args: &[&str], stdin: &[u8]) -> Vec<u8> {
        let output = self.git_output(env, args, stdin);
        assert!(
            output.status.success(),
            "git {args:?} failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// Runs git, requires success and returns its standard output.
    pub(crate) fn git(&self, args: &[&str], stdin: &[u8]) -> Vec<u8> {
        self.git_env(&[], args, stdin)
    }

    /// Standard output of a git command as trimmed text.
    pub(crate) fn git_text(&self, args: &[&str], stdin: &[u8]) -> String {
        String::from_utf8(self.git(args, stdin)).unwrap().trim_end().to_owned()
    }

    /// Stores `content` as a blob and returns its id.
    pub(crate) fn blob(&self, content: &[u8]) -> Oid {
        self.git_text(&["hash-object", "-w", "--stdin"], content).parse().unwrap()
    }

    /// Makes a commit whose tree holds exactly `files` (mode, blob or
    /// commit id, path), without touching the work tree or its index.
    pub(crate) fn commit(&self, files: &[(Mode, Oid, Vec<u8>)]) -> Oid {
        let mut input = Vec::new();
        for (mode, oid, path) in files {
            input.extend_from_slice(format!("{:o} {oid}\t", mode.as_u32()).as_bytes());
            input.extend_from_slice(path);
            input.push(0);
        }
        let index = self.scratch("build-index");
        let env = [("GIT_INDEX_FILE", index.as_path())];
        self.git_env(&env, &["update-index", "-z", "--index-info"], &input);
        let tree = String::from_utf8(self.git_env(&env, &["write-tree"], b"")).unwrap();
        std::fs::remove_file(&index).unwrap();
        self.commit_tree(tree.trim_end())
    }

    /// Makes a commit of an existing tree object.
    pub(crate) fn commit_tree(&self, tree: &str) -> Oid {
        self.git_text(&["commit-tree", "-m", "fixture", tree], b"").parse().unwrap()
    }

    /// The index stock git writes for `commit` with `git read-tree` under
    /// the given settings: entries with zero stat data and a cache-tree.
    pub(crate) fn read_tree(&self, commit: &Oid, config: &[&str]) -> Vec<u8> {
        let index = self.scratch("read-tree-index");
        let commit = commit.to_string();
        let mut args = Vec::new();
        for setting in config {
            args.extend_from_slice(&["-c", setting]);
        }
        args.extend_from_slice(&["read-tree", &commit]);
        self.git_env(&[("GIT_INDEX_FILE", index.as_path())], &args, b"");
        let bytes = std::fs::read(&index).unwrap();
        std::fs::remove_file(&index).unwrap();
        bytes
    }

    /// Everything in `commit`, as `git ls-tree -r -t` lists it: depth
    /// first, each tree in tree order, a tree before what it holds.
    pub(crate) fn ls_tree(&self, commit: &Oid) -> Vec<TreeItem> {
        let output =
            self.git(&["ls-tree", "-r", "-t", "-z", "--full-tree", &commit.to_string()], b"");
        output
            .split(|&byte| byte == 0)
            .filter(|record| !record.is_empty())
            .map(|record| {
                let tab = record.iter().position(|&byte| byte == b'\t').unwrap();
                let head = std::str::from_utf8(&record[..tab]).unwrap();
                let mut fields = head.split(' ');
                let mode = u32::from_str_radix(fields.next().unwrap(), 8).unwrap();
                let _kind = fields.next().unwrap();
                TreeItem {
                    mode: Mode::from_u32(mode).unwrap(),
                    oid: fields.next().unwrap().parse().unwrap(),
                    path: record[tab + 1..].to_vec(),
                }
            })
            .collect()
    }

    /// The root tree of `commit`.
    pub(crate) fn root_tree(&self, commit: &Oid) -> Oid {
        self.git_text(&["rev-parse", &format!("{commit}^{{tree}}")], b"").parse().unwrap()
    }
}

/// Sets the mtime of every listed file and symlink in the work tree to
/// 2020-01-01T00:00:00Z.
///
/// Files written in the same second as the index are "racy": git cannot
/// tell them from files changed right after the index was written, and
/// reads them again. Moving every mtime into the past takes the clock out
/// of the tests.
pub(crate) fn touch_into_the_past(repo: &Repo, items: &[TreeItem]) {
    use std::os::unix::ffi::OsStrExt;
    let files = items.iter().filter(|item| item.mode != Mode::Tree);
    let status = Command::new("touch")
        // -h: the symlink itself, not what it points at.
        .args(["-h", "-t", "202001010000.00"])
        .args(files.map(|item| std::ffi::OsStr::from_bytes(&item.path)))
        .current_dir(repo.work())
        // The time given to touch is local time.
        .env("TZ", "UTC")
        .status()
        .unwrap();
    assert!(status.success(), "touch failed");
}

/// The mtime [`touch_into_the_past`] sets, in seconds since the epoch.
pub(crate) const PAST_MTIME: u32 = 1_577_836_800;

/// One line of `git ls-tree -r -t`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeItem {
    pub(crate) mode: Mode,
    pub(crate) oid: Oid,
    pub(crate) path: Vec<u8>,
}

fn name_of(path: &[u8]) -> &[u8] {
    hr_core::path::split_parent(path).1
}

/// Reports `items` (a depth-first listing with every tree before its
/// content) to a writer session, the way a walk over stored trees would:
/// directories are entered and left, entries are given by name.
pub(crate) fn report_walk(
    session: &mut Session<'_>,
    items: &[TreeItem],
    stat_of: impl FnMut(&TreeItem) -> IndexStat,
) {
    try_report_walk(session, items, stat_of).unwrap();
}

/// [`report_walk`] for a listing the writer may refuse: the first error
/// of the writer is returned.
pub(crate) fn try_report_walk(
    session: &mut Session<'_>,
    items: &[TreeItem],
    mut stat_of: impl FnMut(&TreeItem) -> IndexStat,
) -> Result<(), WriteError> {
    let mut open: Vec<&[u8]> = Vec::new();
    for item in items {
        while let Some(dir) = open.last() {
            if hr_core::path::strip_dir(&item.path, dir).is_some() {
                break;
            }
            session.leave_tree()?;
            open.pop();
        }
        if item.mode == Mode::Tree {
            session.enter_tree(name_of(&item.path), &item.oid)?;
            open.push(&item.path);
        } else {
            session.entry(name_of(&item.path), item.mode, &item.oid, &stat_of(item))?;
        }
    }
    for _ in open {
        session.leave_tree()?;
    }
    Ok(())
}

/// The native index for a tree listing.
pub(crate) fn write_native(
    root_tree: &Oid,
    items: &[TreeItem],
    stat_of: impl FnMut(&TreeItem) -> IndexStat,
    tail: &Tail<'_>,
) -> Vec<u8> {
    let mut writer = IndexWriter::new();
    let mut session = writer.begin(WriteVersion::V4, root_tree);
    report_walk(&mut session, items, stat_of);
    session.finish(tail).unwrap().to_vec()
}

/// An index entry that owns its path, for comparisons and messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnedEntry {
    pub(crate) path: Vec<u8>,
    pub(crate) stat: IndexStat,
    pub(crate) mode: Mode,
    pub(crate) oid: Oid,
    pub(crate) flags: EntryFlags,
}

pub(crate) fn entries_of(index: &Index<'_>) -> Vec<OwnedEntry> {
    let mut entries = index.entries();
    let mut out = Vec::new();
    while let Some(entry) = entries.next() {
        out.push(OwnedEntry {
            path: entry.path.to_vec(),
            stat: entry.stat,
            mode: entry.mode,
            oid: entry.oid,
            flags: entry.flags,
        });
    }
    out
}

/// A cache-tree record: the directory's path, and its entry count and tree
/// id unless git has invalidated it.
pub(crate) type TreeRecord = (Vec<u8>, Option<(u32, Oid)>);

/// The cache-tree of an index, in file order.
pub(crate) fn cache_tree_of(index: &Index<'_>) -> Vec<TreeRecord> {
    let mut out = Vec::new();
    if let Some(tree) = index.cache_tree() {
        let mut nodes = tree.nodes();
        while let Some(node) = nodes.next() {
            out.push((node.path.to_vec(), node.tree.map(|tree| (tree.entry_count, tree.oid))));
        }
    }
    out
}

/// Writes again, with the native writer, what the reader found in
/// `index`: the test of "the writer can produce every byte the reader
/// understood". The index must be one the writer writes: version 4,
/// stage 0, no flags, a fully valid cache-tree, no extension but the
/// cache-tree and the fsmonitor extension, and every fsmonitor entry
/// valid except the gitlinks.
pub(crate) fn rewrite(index: &Index<'_>) -> Vec<u8> {
    assert_eq!(index.version(), Version::V4, "the writer writes version 4");
    let others: Vec<String> = index
        .extensions()
        .filter(|extension| ![EXT_CACHE_TREE, EXT_FSMONITOR].contains(&extension.signature))
        .map(|extension| hr_index::Escaped(&extension.signature).to_string())
        .collect();
    assert!(others.is_empty(), "the writer does not write {others:?}");
    let trees: HashMap<Vec<u8>, Oid> = cache_tree_of(index)
        .into_iter()
        .map(|(path, tree)| (path, tree.expect("an invalidated cache-tree record").1))
        .collect();

    let mut writer = IndexWriter::new();
    let mut session = writer.begin(WriteVersion::V4, &trees[&b""[..]]);
    // Paths of the directories entered and not left.
    let mut open: Vec<Vec<u8>> = Vec::new();
    for entry in entries_of(index) {
        assert_eq!(entry.flags, EntryFlags::default(), "the writer writes no flags");
        let (dir, name) = hr_core::path::split_parent(&entry.path);
        while open.last().is_some_and(|top| hr_core::path::strip_dir(&entry.path, top).is_none()) {
            session.leave_tree().unwrap();
            open.pop();
        }
        // Enter every directory between the innermost open one and `dir`.
        let from = open.last().map_or(0, |top| top.len() + 1);
        if from < dir.len() {
            let mut end = from;
            for component in hr_core::path::components(&dir[from..]) {
                end += component.len();
                let path = dir[..end].to_vec();
                session.enter_tree(component, &trees[&path]).unwrap();
                open.push(path);
                end += 1;
            }
        }
        session.entry(name, entry.mode, &entry.oid, &entry.stat).unwrap();
    }
    for _ in open {
        session.leave_tree().unwrap();
    }

    let fsmonitor = index.fsmonitor();
    if let Some(fsmonitor) = &fsmonitor {
        let gitlinks: Vec<u64> = (0u64..)
            .zip(entries_of(index))
            .filter(|(_, entry)| entry.mode == Mode::Gitlink)
            .map(|(at, _)| at)
            .collect();
        let dirty: Vec<u64> = fsmonitor.dirty.iter().collect();
        assert_eq!(dirty, gitlinks, "the writer marks the gitlinks, and nothing else, not valid");
    }
    let trailer = match index.checksum() {
        Checksum::Sha1 => Trailer::Sha1,
        Checksum::Skipped => Trailer::Zero,
    };
    let tail = Tail {
        fsmonitor_token: fsmonitor.map(|fsmonitor| fsmonitor.token),
        ..Tail::plain(trailer)
    };
    session.finish(&tail).unwrap().to_vec()
}

/// Where two byte strings first differ, for a failure message that is
/// shorter than two megabytes of index.
pub(crate) fn first_difference(a: &[u8], b: &[u8]) -> String {
    let at = a.iter().zip(b).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
    let window = |data: &[u8]| {
        let from = at.saturating_sub(16);
        let to = (at + 16).min(data.len());
        format!("{:?}", hr_index::Escaped(&data[from.min(to)..to]).to_string())
    };
    format!(
        "lengths {} and {}, first difference at offset {at}:\n  left  {}\n  right {}",
        a.len(),
        b.len(),
        window(a),
        window(b)
    )
}

/// Requires two index files to be the same bytes.
#[track_caller]
pub(crate) fn assert_same_bytes(native: &[u8], git: &[u8], what: &str) {
    assert!(
        native == git,
        "{what}: native (left) and git (right) differ; {}",
        first_difference(native, git)
    );
}
