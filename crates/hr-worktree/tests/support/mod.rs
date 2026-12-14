//! Support for the tests that run stock git: a hermetic runner, a small
//! repository with every kind of entry, and the import of a commit's
//! trees into a tree store, which is what snapfs does on a node.

// Not every test binary uses every helper, and none exports one.
#![allow(dead_code, unreachable_pub)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hr_core::{Mode, Oid, TreeEntryRef};
use hr_store::{RecordBuilder, TreeStore};
use hr_worktree::git::{GitCall, GitError, GitOutput, GitRunner, SystemGit};

/// The environment of a commit: who and when, the same in every run.
fn identity() -> Vec<(&'static str, OsString)> {
    [
        ("GIT_AUTHOR_NAME", "Hyperrepo Test"),
        ("GIT_AUTHOR_EMAIL", "test@hyperrepo.invalid"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_NAME", "Hyperrepo Test"),
        ("GIT_COMMITTER_EMAIL", "test@hyperrepo.invalid"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
    ]
    .into_iter()
    .map(|(name, value)| (name, OsString::from(value)))
    .collect()
}

/// Stock git, hermetic, with every call recorded.
#[derive(Debug)]
pub struct Git {
    system: SystemGit,
    /// The user the helpers of this type run git as: git refuses a
    /// repository that belongs to another user, root included.
    user: Option<(u32, u32)>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl Git {
    pub fn new() -> Git {
        let program = std::env::var_os("HR_GIT").unwrap_or_else(|| "git".into());
        Git {
            system: SystemGit::new(Path::new(&program)),
            user: None,
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Stock git whose helpers run as another user; the caller is root.
    ///
    /// In a user namespace of one identity the caller is that one user:
    /// there is nobody to become, and the kernel denies `setgroups`
    /// there, so the helpers run as the caller.
    pub fn as_user(uid: u32, gid: u32) -> Git {
        let one = hr_testkit::privilege::Namespace::detect().one_identity();
        Git { user: (!one).then_some((uid, gid)), ..Git::new() }
    }

    /// Every call so far.
    pub fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }

    /// Run git with extra environment; any exit code.
    pub fn output(&self, cwd: &Path, args: &[&str], env: &[(&str, OsString)]) -> GitOutput {
        let mut all = identity();
        all.extend(env.iter().cloned());
        self.run(&GitCall { cwd, args, env: &all, run_as: self.user }).unwrap()
    }

    /// Run git; it must succeed. Returns stdout.
    pub fn ok(&self, cwd: &Path, args: &[&str]) -> Vec<u8> {
        let output = self.output(cwd, args, &[]);
        assert!(
            output.success(),
            "git {args:?} in {}: {}",
            cwd.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// Run git; it must succeed. Returns stdout as trimmed text.
    pub fn text(&self, cwd: &Path, args: &[&str]) -> String {
        String::from_utf8(self.ok(cwd, args)).unwrap().trim().to_owned()
    }
}

impl GitRunner for Git {
    fn run(&self, call: &GitCall<'_>) -> Result<GitOutput, GitError> {
        self.calls.lock().unwrap().push(call.args.iter().map(|arg| (*arg).to_owned()).collect());
        self.system.run(call)
    }
}

/// A directory for one test, removed on drop.
#[derive(Debug)]
pub struct Scratch(pub PathBuf);

impl Scratch {
    /// A fresh directory below `base`, or below the system's temporary
    /// directory.
    pub fn new(base: Option<&Path>, name: &str) -> Scratch {
        let base = base.map_or_else(std::env::temp_dir, Path::to_path_buf);
        let dir = base.join(format!("hr-worktree-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir.canonicalize().unwrap())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A repository and one of its commits.
#[derive(Debug, Clone)]
pub struct Repo {
    pub dir: PathBuf,
    pub commit: Oid,
    pub root_tree: Oid,
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// A repository with one commit that has every kind of entry a working
/// tree can hold: files, an executable, a symlink, nested directories,
/// an ignore file, names with spaces and bytes above ASCII.
pub fn small_repo(git: &Git, dir: &Path) -> Repo {
    std::fs::create_dir_all(dir).unwrap();
    git.ok(dir, &["init", "--quiet", "--initial-branch=main", "."]);
    write(&dir.join("README.md"), "# fixture\n");
    write(&dir.join(".gitignore"), "target/\n*.log\n");
    write(&dir.join("src/main.rs"), "fn main() {}\n");
    write(&dir.join("src/lib/deep/mod.rs"), "pub fn deep() {}\n");
    write(&dir.join("src/lib/util.rs"), "pub fn util() {}\n");
    write(&dir.join("docs/guide.md"), "guide\n");
    write(&dir.join("docs/with space/a file.txt"), "spaces\n");
    write(&dir.join("docs/na\u{ef}ve.txt"), "bytes above ascii\n");
    write(&dir.join("bin/run"), "#!/bin/sh\necho run\n");
    write(&dir.join("empty"), "");
    std::fs::set_permissions(dir.join("bin/run"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("README.md", dir.join("link")).unwrap();
    git.ok(dir, &["add", "--all"]);
    git.ok(dir, &["commit", "--quiet", "--message", "one"]);
    commit_of(git, dir, "HEAD")
}

/// The commit and root tree a revision names.
pub fn commit_of(git: &Git, dir: &Path, revision: &str) -> Repo {
    let commit = git.text(dir, &["rev-parse", "--verify", &format!("{revision}^{{commit}}")]);
    let tree = git.text(dir, &["rev-parse", "--verify", &format!("{revision}^{{tree}}")]);
    Repo {
        dir: dir.to_path_buf(),
        commit: commit.parse().unwrap(),
        root_tree: tree.parse().unwrap(),
    }
}

/// Import every tree of a commit into a tree store, from stock
/// `git ls-tree`, and open the store read-only as the agent does.
pub fn import_trees(git: &Git, repo: &Repo, store: &Path) -> TreeStore {
    let listing = git.ok(
        &repo.dir,
        &["ls-tree", "-r", "-t", "-l", "-z", "--full-tree", &repo.commit.to_string()],
    );
    // Per directory: its tree and its entries, in the order git lists
    // them, which is tree order.
    type Entry = (Vec<u8>, u32, Oid, u64);
    let mut trees: BTreeMap<Vec<u8>, (Oid, Vec<Entry>)> = BTreeMap::new();
    trees.insert(Vec::new(), (repo.root_tree, Vec::new()));
    for line in listing.split(|byte| *byte == 0).filter(|line| !line.is_empty()) {
        let tab = line.iter().position(|byte| *byte == b'\t').unwrap();
        let (meta, path) = (std::str::from_utf8(&line[..tab]).unwrap(), &line[tab + 1..]);
        let mut fields = meta.split_whitespace();
        let raw_mode = u32::from_str_radix(fields.next().unwrap(), 8).unwrap();
        let kind = fields.next().unwrap();
        let oid: Oid = fields.next().unwrap().parse().unwrap();
        let size = fields.next().unwrap().parse::<u64>().unwrap_or(0);
        let (parent, name) = match path.iter().rposition(|byte| *byte == b'/') {
            Some(slash) => (&path[..slash], &path[slash + 1..]),
            None => (&path[..0], path),
        };
        trees.get_mut(parent).unwrap().1.push((name.to_vec(), raw_mode, oid, size));
        if kind == "tree" {
            trees.insert(path.to_vec(), (oid, Vec::new()));
        }
    }
    let writer = TreeStore::open(store).unwrap();
    let mut batch = writer.batch().unwrap();
    let mut builder = RecordBuilder::new();
    for (tree, entries) in trees.values() {
        for (name, raw_mode, oid, size) in entries {
            let mode = Mode::canonicalize(*raw_mode).unwrap();
            let entry = TreeEntryRef::new(name, mode, *oid, *size, None).unwrap();
            builder.push_with_raw_mode(&entry, *raw_mode).unwrap();
        }
        let record = builder.finish(tree).unwrap().to_vec();
        batch.add(&record).unwrap();
    }
    batch.commit().unwrap();
    drop(writer);
    TreeStore::open_read_only(store).unwrap()
}

/// A hook that answers "nothing changed since the token": it prints the
/// token it was given, which is its last argument, and no path.
pub fn quiet_hook(bin_dir: &Path) {
    std::fs::create_dir_all(bin_dir).unwrap();
    let hook = bin_dir.join("hr-fsmonitor");
    std::fs::write(&hook, "#!/bin/sh\nfor last; do :; done\nprintf '%s\\000' \"$last\"\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A path as text.
pub fn text(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

/// Bytes as a path.
pub fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}
