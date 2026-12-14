//! Support for the tests that run stock git: a hermetic runner, a small
//! repository with every kind of entry, and the import of a commit's
//! trees into a tree store, which is what snapfs does on a node.
//!
//! The same helpers as `crates/hr-worktree/tests/support/mod.rs`: test
//! support is not shared between crates through a product crate.

// Not every test binary uses every helper, and none exports one.
#![allow(dead_code, unreachable_pub)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hr_common::View;
use hr_core::{EntryKind, Mode, Oid, TreeEntryRef};
use hr_store::{RecordBuilder, TreeSnapshot, TreeStore};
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

/// Whether this process is root of a user namespace of one identity (a
/// unprivileged user namespace): the tier the machine gives is then the rootless one, and
/// the one owner is the process itself.
pub fn one_identity() -> bool {
    hr_testkit::privilege::Namespace::detect().one_identity()
}

/// The tier this machine gives a worktree: privileged on real root,
/// rootless as root of a user namespace.
pub fn machine_tier() -> hr_common::Tier {
    if one_identity() { hr_common::Tier::Rootless } else { hr_common::Tier::Privileged }
}

/// Run a command as an owner.
pub trait AsOwner {
    /// As `uid` and `gid` on real root. In a user namespace of one
    /// identity the process is the one owner: nothing is switched (the
    /// kernel denies `setgroups` there, which a switch needs).
    fn owner(&mut self, uid: u32, gid: u32) -> &mut Self;
}

impl AsOwner for std::process::Command {
    fn owner(&mut self, uid: u32, gid: u32) -> &mut Self {
        use std::os::unix::process::CommandExt;
        if one_identity() { self } else { self.uid(uid).gid(gid) }
    }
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
        Git { user: (!one_identity()).then_some((uid, gid)), ..Git::new() }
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

/// A path as text.
pub fn text(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

/// Bytes as a path.
pub fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

/// Set the modification time of `path` to a whole second, without
/// following a symlink.
// `utimensat(2)`: std has no call that does not follow a symlink.
#[allow(unsafe_code)]
pub fn set_mtime(path: &Path, seconds: i64) {
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let time = libc::timespec { tv_sec: seconds, tv_nsec: 0 };
    let times = [time, time];
    // SAFETY: `c` is a NUL-terminated path and `times` an array of two
    // timespecs, both alive across the call.
    let status = unsafe {
        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW)
    };
    assert_eq!(status, 0, "utimensat {}", path.display());
}

/// Give the files of a plain checkout the contract's values, as far as
/// a plain file system carries them: the view's owner and the clean
/// modification time.
pub fn carry_contract(trees: &TreeSnapshot, tree: &Oid, dir: &Path, view: View) {
    for entry in trees.get(tree).unwrap().iter() {
        let entry = entry.unwrap();
        let path = dir.join(path_of(entry.name()));
        if entry.kind() == EntryKind::Tree {
            carry_contract(trees, entry.oid(), &path, view);
        } else {
            std::os::unix::fs::lchown(&path, Some(view.uid), Some(view.gid)).unwrap();
            set_mtime(&path, hr_core::clean_mtime(entry.oid()));
        }
    }
    std::os::unix::fs::lchown(dir, Some(view.uid), Some(view.gid)).unwrap();
    set_mtime(dir, hr_core::clean_mtime(tree));
}

/// A plain checkout of a commit at `dir`, with the contract's values:
/// what stands in for a snapshot directory where no snapfs runs.
pub fn plain_snapshot(git: &Git, repo: &Repo, trees: &TreeSnapshot, dir: &Path, view: View) {
    std::fs::create_dir_all(dir).unwrap();
    let prefix = format!("--prefix={}/", dir.display());
    let scratch = dir.with_extension("index");
    let env = [("GIT_INDEX_FILE", OsString::from(&scratch))];
    for args in
        [&["read-tree", &repo.commit.to_string()][..], &["checkout-index", "--all", &prefix]]
    {
        let output = git.output(&repo.dir, args, &env);
        assert!(output.success(), "{output:?}");
    }
    let _ = std::fs::remove_file(&scratch);
    carry_contract(trees, &repo.root_tree, dir, view);
}

/// Unmount everything below `mounts` and remove both directories.
pub fn unmount_and_remove(mounts: &Path, data: &Path) {
    let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut points: Vec<PathBuf> = table
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .map(PathBuf::from)
        .filter(|point| point.starts_with(mounts))
        .collect();
    points.sort();
    for point in points.iter().rev() {
        let plain = std::process::Command::new("umount").arg(point).output();
        if !plain.is_ok_and(|output| output.status.success()) {
            let _ = std::process::Command::new("umount").arg("-l").arg(point).output();
        }
    }
    let _ = std::fs::remove_dir_all(mounts);
    let _ = std::fs::remove_dir_all(data);
}
