//! What this crate writes for stock git, checked by the stock binary:
//! the hand-made gitdir, the pinned configuration, the native index,
//! templates, and the plain checkout an eject leaves. No mount and no
//! privilege: the "worktree" is a plain directory, which is all git
//! sees of one.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use hr_common::error::{Classify, ErrorKind};
use hr_common::layout::VolumeLayout;
use hr_common::{Epoch, Slot, Stamp, Tier, Token, View, WorktreeId, WorktreeState};
use hr_core::{IndexStat, Oid, PathHash};
use hr_index::{Checksum, Index};
use hr_store::TreeStore;
use hr_worktree::gitdir::{self, GitDirSpec, Head};
use hr_worktree::lifecycle::{eject, find_record};
use hr_worktree::template::{self, TemplateCache, TemplateEnv, TemplateKey};
use hr_worktree::{Record, WorktreeError};

use support::{Git, Repo, Scratch, commit_of, import_trees, path_of, quiet_hook, small_repo, text};

const VIEW: View = View { contract: 1, uid: 1000, gid: 1000 };

fn id(byte: u8) -> WorktreeId {
    WorktreeId::from_bytes([byte; 16])
}

/// A volume with a common dir, a mirror that holds the fixture's
/// history, and the fixture's trees in a store.
struct Stage {
    scratch: Scratch,
    git: Git,
    repo: Repo,
    trees: TreeStore,
    volume: VolumeLayout,
    mirror: PathBuf,
    slot_root: PathBuf,
}

impl Stage {
    fn new(name: &str) -> Stage {
        let scratch = Scratch::new(None, name);
        let git = Git::new();
        let dir = scratch.path();
        let repo = small_repo(&git, &dir.join("source"));
        let mirror = dir.join("node/mirror.git");
        std::fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        git.ok(dir, &["clone", "--quiet", "--bare", &text(&repo.dir), &text(&mirror)]);
        let trees = import_trees(&git, &repo, &dir.join("node/store/trees"));
        let volume = VolumeLayout::of_volume(&dir.join("volume"));
        std::fs::create_dir_all(&volume.root).unwrap();
        gitdir::ensure_common_dir(
            &volume.common_dir(),
            &mirror,
            "https://example.invalid/monorepo.git",
            &git,
        )
        .unwrap();
        quiet_hook(&dir.join("bin"));
        let slot_root = dir.join("wt");
        Stage { scratch, git, repo, trees, volume, mirror, slot_root }
    }

    fn slot_path(&self, number: u16) -> PathBuf {
        Slot::new(number).unwrap().path(&self.slot_root)
    }

    fn hook_command(&self, worktree: WorktreeId) -> String {
        format!("{} --wt {worktree}", self.scratch.path().join("bin/hr-fsmonitor").display())
    }

    /// A worktree as creation makes one, in a plain directory: the
    /// gitdir, the `.git` file, the given index, and the files stock
    /// git checks out from it.
    fn worktree(&self, worktree: WorktreeId, slot: u16, index: &[u8]) -> PathBuf {
        let slot_path = self.slot_path(slot);
        std::fs::create_dir_all(&slot_path).unwrap();
        let gitdir = self.volume.gitdir(worktree);
        gitdir::write_gitdir(&GitDirSpec {
            worktree,
            gitdir: gitdir.clone(),
            slot_path: slot_path.clone(),
            upper: slot_path.clone(),
            head: Head::Detached(self.repo.commit),
            hook_command: self.hook_command(worktree),
            owner: None,
        })
        .unwrap();
        template::write_index_file(&gitdir::index_path(&gitdir), index).unwrap();
        self.git.ok(&slot_path, &["-c", "core.fsmonitor=false", "checkout-index", "--all"]);
        slot_path
    }

    fn native(&self, worktree: WorktreeId) -> Vec<u8> {
        template::native_index(
            &self.trees.snapshot(),
            &self.repo.root_tree,
            VIEW,
            &Token::creation(worktree),
        )
        .unwrap()
    }

    /// `git status` as the guard and the tests read it: both streams.
    fn status(&self, worktree: &Path, hook: bool) -> (String, String) {
        let mut args = vec!["status", "--porcelain=v2", "--untracked-files=all", "--ignored"];
        if !hook {
            args.splice(0..0, ["-c", "core.fsmonitor=false"]);
        }
        let output = self.git.output(worktree, &args, &[]);
        assert!(output.success(), "{output:?}");
        (String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
    }
}

#[test]
fn stock_git_accepts_the_common_dir_and_a_hand_made_gitdir() {
    let stage = Stage::new("gitdir");
    let git = &stage.git;
    let common = stage.volume.common_dir();
    let worktree = id(0x11);
    let slot = stage.worktree(worktree, 0, &stage.native(worktree));
    let gitdir = stage.volume.gitdir(worktree);

    // The layout git derives from the files.
    assert_eq!(git.text(&slot, &["rev-parse", "--git-dir"]), text(&gitdir));
    assert_eq!(git.text(&slot, &["rev-parse", "--git-common-dir"]), text(&common));
    assert_eq!(git.text(&slot, &["rev-parse", "--show-toplevel"]), text(&slot));
    assert_eq!(git.text(&slot, &["rev-parse", "--is-bare-repository"]), "false");
    assert_eq!(git.text(&slot, &["rev-parse", "HEAD"]), stage.repo.commit.to_string());

    // git worktree list: there, detached, locked with our reason.
    let listed = git.text(&common, &["worktree", "list", "--porcelain"]);
    let entry = listed
        .split("\n\n")
        .find(|entry| entry.starts_with(&format!("worktree {}", slot.display())))
        .unwrap_or_else(|| panic!("{listed}"));
    assert!(entry.contains(&format!("HEAD {}", stage.repo.commit)), "{entry}");
    assert!(entry.contains("\ndetached"), "{entry}");
    assert!(entry.contains(&format!("locked {}", gitdir::LOCKED_REASON.trim_end())), "{entry}");
    // The common dir is no worktree anyone uses. Seen from itself it is
    // bare; seen from a worktree its HEAD names a branch of its own, so
    // every real branch is free.
    assert!(listed.starts_with(&format!("worktree {}\nbare\n", common.display())), "{listed}");
    let from_worktree = git.text(&slot, &["worktree", "list", "--porcelain"]);
    assert!(
        from_worktree.contains(&format!("branch refs/heads/{}", gitdir::COMMON_HEAD_BRANCH)),
        "{from_worktree}"
    );

    // Neither prune nor fsck has anything to say, also when the mount is
    // absent.
    let prune =
        git.output(&common, &["worktree", "prune", "--dry-run", "--verbose", "--expire=now"], &[]);
    assert!(prune.success() && prune.stdout.is_empty() && prune.stderr.is_empty(), "{prune:?}");
    let fsck = git.output(&slot, &["fsck", "--no-dangling"], &[]);
    assert!(fsck.success() && fsck.stdout.is_empty(), "{fsck:?}");
    let away = stage.scratch.path().join("away");
    std::fs::rename(&slot, &away).unwrap();
    let prune = git.output(&common, &["worktree", "prune", "--verbose", "--expire=now"], &[]);
    assert!(prune.success() && prune.stdout.is_empty() && prune.stderr.is_empty(), "{prune:?}");
    assert!(gitdir.is_dir());
    std::fs::rename(&away, &slot).unwrap();

    // Status is clean: with the hook vouching, and with git looking at
    // every file itself.
    assert_eq!(stage.status(&slot, true), (String::new(), String::new()));
    assert_eq!(stage.status(&slot, false), (String::new(), String::new()));

    // The effective configuration is the pinned one.
    assert_eq!(gitdir::audit_config(&slot, &stage.mirror, git).unwrap(), [] as [String; 0]);
    git.ok(&common, &["config", "index.skipHash", "false"]);
    git.ok(&common, &["config", "core.bare", "false"]);
    git.ok(&common, &["config", "--unset", "gc.auto"]);
    let differences = gitdir::audit_config(&slot, &stage.mirror, git).unwrap();
    assert_eq!(differences.len(), 3, "{differences:#?}");
    let elsewhere = stage.scratch.path().join("other-mirror.git");
    assert_eq!(gitdir::audit_config(&slot, &elsewhere, git).unwrap().len(), 4);
    // Making sure of the common dir again sets exactly what differs.
    let before = git.calls().len();
    gitdir::ensure_common_dir(&common, &stage.mirror, "https://example.invalid/monorepo.git", git)
        .unwrap();
    let set: Vec<Vec<String>> = git.calls()[before..].to_vec();
    assert_eq!(set.len(), 4, "{set:#?}");
    assert_eq!(gitdir::audit_config(&slot, &stage.mirror, git).unwrap(), [] as [String; 0]);
    let before = git.calls().len();
    gitdir::ensure_common_dir(&common, &stage.mirror, "https://example.invalid/monorepo.git", git)
        .unwrap();
    assert_eq!(git.calls().len(), before + 1, "only the listing");

    // The remote: fetch reads the mirror, push goes upstream, and
    // "unpushed" is defined on its remote-tracking refs.
    let remotes = git.text(&slot, &["remote", "--verbose"]);
    assert!(remotes.contains(&format!("origin\t{} (fetch)", stage.mirror.display())), "{remotes}");
    assert!(remotes.contains("origin\thttps://example.invalid/monorepo.git (push)"), "{remotes}");
    let unpushed = |slot: &Path| git.text(slot, &gitdir::UNPUSHED);
    assert_eq!(unpushed(&slot), stage.repo.commit.to_string());
    git.ok(&slot, &["fetch", "--quiet", "origin"]);
    assert_eq!(
        git.text(&common, &["rev-parse", "refs/remotes/origin/main"]),
        stage.repo.commit.to_string()
    );
    assert_eq!(unpushed(&slot), "");

    // After creation stock git owns the state: a branch, a commit.
    git.ok(&slot, &["checkout", "--quiet", "-b", "main"]);
    assert_eq!(git.text(&slot, &gitdir::SYMBOLIC_HEAD), "main");
    std::fs::write(slot.join("README.md"), "changed\n").unwrap();
    git.ok(
        &slot,
        &["-c", "core.fsmonitor=false", "commit", "--quiet", "--all", "--message", "two"],
    );
    assert_eq!(unpushed(&slot), git.text(&slot, &gitdir::REV_PARSE_HEAD));
    // A second worktree cannot take the branch through stock git.
    let second = id(0x22);
    let other = stage.worktree(second, 1, &stage.native(second));
    assert!(!git.output(&other, &["checkout", "--quiet", "main"], &[]).success());

    // An id is used once.
    let spec = GitDirSpec {
        worktree,
        gitdir: gitdir.clone(),
        slot_path: slot.clone(),
        upper: slot.clone(),
        head: Head::Detached(stage.repo.commit),
        hook_command: stage.hook_command(worktree),
        owner: None,
    };
    assert_eq!(gitdir::write_gitdir(&spec).unwrap_err().code(), "worktree.io");

    // A partial gitdir is completed, and what git wrote stays.
    assert_eq!(gitdir::operation_in_progress(&gitdir), None);
    std::fs::write(gitdir.join("MERGE_HEAD"), "x").unwrap();
    assert_eq!(gitdir::operation_in_progress(&gitdir), Some("MERGE_HEAD"));
    std::fs::remove_file(gitdir.join("MERGE_HEAD")).unwrap();
    std::fs::remove_file(gitdir.join("locked")).unwrap();
    std::fs::write(gitdir.join("commondir"), "").unwrap();
    assert_eq!(gitdir::missing_files(&gitdir), ["commondir", "locked"]);
    assert_eq!(gitdir::repair_gitdir(&spec).unwrap(), ["commondir", "locked"]);
    assert!(gitdir::missing_files(&gitdir).is_empty());
    assert_eq!(git.text(&slot, &gitdir::SYMBOLIC_HEAD), "main");
    assert_eq!(stage.status(&slot, false), (String::new(), String::new()));

    // A parked worktree that comes back elsewhere is listed there.
    let moved = stage.slot_path(7);
    gitdir::set_slot_path(&gitdir, &moved, None).unwrap();
    let listed = git.text(&common, &["worktree", "list", "--porcelain"]);
    assert!(listed.contains(&format!("worktree {}", moved.display())), "{listed}");

    // Deleted by path: gone for git, and the other one is untouched.
    gitdir::remove_gitdir(&gitdir).unwrap();
    gitdir::remove_gitdir(&gitdir).unwrap();
    let listed = git.text(&common, &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains(&text(&moved)) && listed.contains(&text(&other)), "{listed}");
}

/// The expected stat words of an index entry, from the tree records.
fn contract_stat(trees: &TreeStore, root: &Oid, path: &[u8]) -> Option<IndexStat> {
    let snapshot = trees.snapshot();
    let mut tree = *root;
    let mut components = path.split(|byte| *byte == b'/').peekable();
    let mut dir = Vec::new();
    while let Some(name) = components.next() {
        let entry = snapshot.lookup(&tree, name).unwrap().unwrap();
        if components.peek().is_none() {
            return IndexStat::for_entry(&entry, &PathHash::of_path(&dir), VIEW.owner());
        }
        tree = *entry.oid();
        if !dir.is_empty() {
            dir.push(b'/');
        }
        dir.extend_from_slice(name);
    }
    None
}

/// The index stock git writes for a commit with `git read-tree` under
/// the pinned configuration.
fn stock_read_tree(git: &Git, repo: &Repo, scratch: &Path) -> Vec<u8> {
    let file = scratch.join(format!("stock-{}.index", repo.commit));
    let output = git.output(
        &repo.dir,
        &[
            "-c",
            "index.version=4",
            "-c",
            "index.skipHash=true",
            "read-tree",
            &repo.commit.to_string(),
        ],
        &[("GIT_INDEX_FILE", OsString::from(&file))],
    );
    assert!(output.success(), "{output:?}");
    std::fs::read(file).unwrap()
}

#[test]
fn the_native_index_is_the_index_stock_git_writes() {
    let stage = Stage::new("index");
    let git = &stage.git;
    let trees = stage.trees.snapshot();

    // INV-INDEX-EQUIV, first half: at zero stat fields the bytes are
    // stock git's.
    let plain = template::read_tree_index(&trees, &stage.repo.root_tree).unwrap();
    assert_eq!(plain, stock_read_tree(git, &stage.repo, stage.scratch.path()));

    // The same walk with the contract's stat words and the token.
    let worktree = id(0x33);
    let native = stage.native(worktree);
    let parsed = Index::parse(&native).unwrap();
    assert_eq!(parsed.checksum(), Checksum::Skipped);
    parsed.check_cache_tree().unwrap();
    let fsmonitor = parsed.fsmonitor().unwrap();
    assert!(fsmonitor.all_valid());
    assert_eq!(Token::parse(fsmonitor.token), Ok(Token::creation(worktree)));
    let plain_parsed = Index::parse(&plain).unwrap();
    assert_eq!(parsed.entry_count(), plain_parsed.entry_count());
    let (mut entries, mut plain_entries) = (parsed.entries(), plain_parsed.entries());
    let mut seen = 0;
    while let (Some(entry), Some(zero)) = (entries.next(), plain_entries.next()) {
        assert_eq!((entry.path, entry.mode, entry.oid), (zero.path, zero.mode, zero.oid));
        let expected = contract_stat(&stage.trees, &stage.repo.root_tree, entry.path).unwrap();
        assert_eq!(entry.stat, expected, "{}", String::from_utf8_lossy(entry.path));
        assert_eq!((entry.stat.uid, entry.stat.gid), (VIEW.uid, VIEW.gid));
        assert!(entry.stat.mtime_sec >= 1_000_000_000, "a clean time is in the contract window");
        assert_eq!(entry.stat.mtime_sec, entry.stat.ctime_sec);
        seen += 1;
    }
    assert_eq!(seen, 11);

    // Stock git reads it as the commit: the entries, and the tree the
    // cache-tree stands for.
    let file = stage.scratch.path().join("native.index");
    std::fs::write(&file, &native).unwrap();
    let env = [("GIT_INDEX_FILE", OsString::from(&file))];
    let staged = git.output(
        &stage.repo.dir,
        &["-c", "core.fsmonitor=false", "ls-files", "--stage", "-z"],
        &env,
    );
    let listed = git.ok(&stage.repo.dir, &["ls-tree", "-r", "-z", "HEAD"]);
    let from_tree: Vec<String> = String::from_utf8(listed)
        .unwrap()
        .split_terminator('\0')
        .map(|line| {
            let (meta, path) = line.split_once('\t').unwrap();
            let mut fields = meta.split(' ');
            let (mode, _, oid) = (fields.next().unwrap(), fields.next(), fields.next().unwrap());
            format!("{mode} {oid} 0\t{path}")
        })
        .collect();
    let from_index: Vec<String> = String::from_utf8(staged.stdout)
        .unwrap()
        .split_terminator('\0')
        .map(str::to_owned)
        .collect();
    assert_eq!(from_index, from_tree);
    let written = git.output(&stage.repo.dir, &["-c", "core.fsmonitor=false", "write-tree"], &env);
    assert_eq!(String::from_utf8(written.stdout).unwrap().trim(), stage.repo.root_tree.to_string());
    let diff = git.output(
        &stage.repo.dir,
        &["-c", "core.fsmonitor=false", "diff-index", "--cached", "HEAD"],
        &env,
    );
    assert!(diff.success() && diff.stdout.is_empty(), "{diff:?}");

    // A tree the store does not hold is a miss, not a guess.
    let absent = Oid::from_bytes([0x5a; 20]);
    let error =
        template::native_index(&trees, &absent, VIEW, &Token::creation(worktree)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Missing);
}

#[test]
fn the_native_index_equals_read_tree_on_a_generated_history() {
    let scratch = Scratch::new(None, "generated");
    let git = Git::new();
    let dir = scratch.path().join("repo");
    let info = hr_testkit::generate_fixture(
        &dir,
        &hr_testkit::FixtureConfig { seed: 0x6872_2d77_7472_6565, files: 400, commits: 12 },
    )
    .unwrap();
    let mut revisions = vec!["HEAD".to_owned(), "HEAD~5".to_owned()];
    revisions.extend(info.branches.iter().take(3).cloned());
    revisions.extend(info.tags.iter().take(2).cloned());
    let mut compared = 0;
    for (number, revision) in revisions.iter().enumerate() {
        let repo = commit_of(&git, &dir, revision);
        let trees = import_trees(&git, &repo, &scratch.path().join(format!("trees-{number}")));
        let native = template::read_tree_index(&trees.snapshot(), &repo.root_tree).unwrap();
        assert_eq!(native, stock_read_tree(&git, &repo, scratch.path()), "{revision}");
        compared += Index::parse(&native).unwrap().entry_count();
    }
    assert!(compared > 400, "{compared} entries compared");
}

/// The work tree path an index's untracked cache names.
fn untracked_location(index: &[u8]) -> Option<String> {
    let parsed = Index::parse(index).unwrap();
    let extension = parsed.extensions().find(|extension| extension.signature == *b"UNTR")?;
    // One length byte is enough for a path of a test.
    let ident = &extension.data[1..=usize::from(extension.data[0])];
    let ident = String::from_utf8_lossy(ident);
    let location = ident.strip_prefix("Location ")?;
    Some(location[..location.rfind(", system ")?].to_owned())
}

#[test]
fn a_template_is_verified_once_and_delivered_by_copy_with_two_patches() {
    let stage = Stage::new("template");
    let root = stage.scratch.path().join("node/templates");
    let cache = TemplateCache::new(&root, 2);
    let env = TemplateEnv {
        git_version: stage.git.text(stage.scratch.path(), &["version"]),
        slot_root: stage.slot_root.clone(),
        info_exclude: 0,
        excludes_file: 0,
        uname: "any".into(),
    };
    let key = TemplateKey { view: VIEW, commit: stage.repo.commit, env: env.key() };
    assert!(cache.get(&key).unwrap().is_none());

    // A template without an untracked cache: the native index for the
    // placeholder id. Delivered, it is byte for byte the native index
    // of the worktree it is delivered to.
    let placeholder = stage.native(WorktreeId::PLACEHOLDER);
    let stored = cache.store(&key, &placeholder, None).unwrap();
    assert_eq!(
        (stored.index_len(), stored.has_untracked_cache()),
        (placeholder.len() as u64, false)
    );
    assert_eq!(std::fs::metadata(cache.path(&key)).unwrap().len(), 4096 + placeholder.len() as u64);
    let worktree = id(0x44);
    let dest = stage.scratch.path().join("delivered.index");
    let template = TemplateCache::new(&root, 2).get(&key).unwrap().unwrap();
    assert_eq!(
        template.deliver(&dest, &stage.slot_path(3), worktree).unwrap(),
        placeholder.len() as u64
    );
    assert_eq!(std::fs::read(&dest).unwrap(), stage.native(worktree));

    // What must not become a template.
    let refused = |index: &[u8], baked: Option<&Path>| {
        let error = cache.store(&key, index, baked).unwrap_err();
        assert!(matches!(error, WorktreeError::Index(_)), "{error}");
    };
    let trees = stage.trees.snapshot();
    refused(&template::read_tree_index(&trees, &stage.repo.root_tree).unwrap(), None);
    refused(&placeholder, Some(&stage.slot_path(999)));
    refused(&placeholder[..placeholder.len() - 3], None);

    // Damage is found at the first open, the file is deleted, and the
    // caller sees a miss.
    let path = cache.path(&key);
    let intact = std::fs::read(&path).unwrap();
    for (what, at) in [("header", 40), ("header padding", 2000), ("index", 4096 + 200)] {
        let mut damaged = intact.clone();
        damaged[at] ^= 0x10;
        std::fs::write(&path, &damaged).unwrap();
        assert!(TemplateCache::new(&root, 2).get(&key).unwrap().is_none(), "{what}");
        assert!(!path.exists(), "{what}");
    }
    std::fs::write(&path, &intact[..intact.len() - 1]).unwrap();
    assert!(TemplateCache::new(&root, 2).get(&key).unwrap().is_none());
    // A template of another key under this name is not this template.
    let other = TemplateKey { env: key.env + 1, ..key };
    std::fs::write(&path, &intact).unwrap();
    std::fs::rename(&path, cache.path(&other)).unwrap();
    assert!(TemplateCache::new(&root, 2).get(&other).unwrap().is_none());

    // A template with the untracked cache one stock status adds, at the
    // template slot.
    let baker = WorktreeId::PLACEHOLDER;
    let baked_at = stage.worktree(baker, 999, &placeholder);
    let status = stage.git.output(
        &baked_at,
        &["status", "--porcelain=v2"],
        &[("GIT_OPTIONAL_LOCKS", OsString::from("1"))],
    );
    assert!(status.success() && status.stdout.is_empty() && status.stderr.is_empty(), "{status:?}");
    let baked = std::fs::read(gitdir::index_path(&stage.volume.gitdir(baker))).unwrap();
    assert_eq!(untracked_location(&baked).as_deref(), Some(text(&baked_at).as_str()));
    refused(&baked, None);
    refused(&baked, Some(&stage.slot_path(998)));
    let stored = TemplateCache::new(&root, 2).store(&key, &baked, Some(&baked_at)).unwrap();
    assert!(stored.has_untracked_cache());

    // Delivered to another slot: the two places differ and nothing else
    // does, and stock git takes it as its own.
    let target = id(0x55);
    let slot = stage.slot_path(4);
    let delivered = stage.scratch.path().join("baked.index");
    stored.deliver(&delivered, &slot, target).unwrap();
    let patched = std::fs::read(&delivered).unwrap();
    assert_eq!(patched.len(), baked.len());
    assert_eq!(untracked_location(&patched).as_deref(), Some(text(&slot).as_str()));
    let token = Token::parse(Index::parse(&patched).unwrap().fsmonitor().unwrap().token).unwrap();
    assert_eq!(token, Token::creation(target));
    let differing = patched.iter().zip(&baked).filter(|(a, b)| a != b).count();
    assert!(differing <= 26 + 3, "{differing} bytes differ");
    let worktree_dir = stage.worktree(target, 4, &patched);
    assert_eq!(stage.status(&worktree_dir, true), (String::new(), String::new()));
    let after = std::fs::read(gitdir::index_path(&stage.volume.gitdir(target))).unwrap();
    assert_eq!(after, patched, "a clean status wrote the index");
    // A slot path of another length is an error, never a rewrite.
    let long = stage.slot_root.join("s0000");
    assert!(matches!(stored.deliver(&delivered, &long, target), Err(WorktreeError::Index(_))));
}

#[test]
fn templates_of_live_commits_and_the_most_recently_used_others_are_kept() {
    let stage = Stage::new("prune");
    let root = stage.scratch.path().join("node/templates");
    let cache = TemplateCache::new(&root, 2);
    let index = stage.native(WorktreeId::PLACEHOLDER);
    let key = |byte: u8| TemplateKey { view: VIEW, commit: Oid::from_bytes([byte; 20]), env: 7 };
    for byte in 1..=5 {
        cache.store(&key(byte), &index, None).unwrap();
    }
    assert_eq!(cache.prune(&[]).unwrap(), 3);
    // The two stored last are the most recently used.
    assert!(cache.path(&key(4)).exists() && cache.path(&key(5)).exists());
    for byte in 1..=3 {
        cache.store(&key(byte), &index, None).unwrap();
    }
    // A delivery is a use; a live commit is kept whatever its use.
    cache.get(&key(4)).unwrap().unwrap();
    let live = [key(5).commit];
    assert_eq!(cache.prune(&live).unwrap(), 2);
    let left: Vec<u8> = (1..=5).filter(|byte| cache.path(&key(*byte)).exists()).collect();
    assert_eq!(left, [3, 4, 5]);
    assert!(cache.get(&key(1)).unwrap().is_none());
    // A process that opened nothing ranks by the files' times and still
    // keeps the live one.
    let fresh = TemplateCache::new(&root, 0);
    assert_eq!(fresh.prune(&live).unwrap(), 2);
    assert!(fresh.get(&key(5)).unwrap().is_some());
    assert_eq!(TemplateCache::new(&stage.scratch.path().join("absent"), 1).prune(&[]).unwrap(), 0);
}

#[test]
fn eject_leaves_a_plain_checkout_with_unchanged_status() {
    let stage = Stage::new("eject");
    let git = &stage.git;
    let worktree = id(0x66);
    let slot = stage.worktree(worktree, 0, &stage.native(worktree));
    let record = Record {
        id: worktree,
        name: "leaving".into(),
        state: WorktreeState::Live,
        tier: Tier::Privileged,
        slot: Slot::new(0),
        view: VIEW,
        base: stage.repo.commit,
        root_tree: stage.repo.root_tree,
        creation_epoch: Epoch(1),
        creation_stamp: Stamp::from_ctime_ns(2),
        created_unix_ms: 3,
        guard_stamp: None,
        attach_stamp: None,
        forced: false,
        deleting: false,
        link: None,
    };
    std::fs::create_dir_all(stage.volume.worktree(worktree)).unwrap();
    std::fs::write(stage.volume.record(worktree), record.encode()).unwrap();

    // Work of every kind, made with stock git and plain file calls.
    let off = ["-c", "core.fsmonitor=false"];
    let run = |args: &[&str]| {
        let mut all = off.to_vec();
        all.extend_from_slice(args);
        git.ok(&slot, &all);
    };
    run(&["checkout", "--quiet", "-b", "leaving"]);
    std::fs::write(slot.join("README.md"), "edited, not staged\n").unwrap();
    std::fs::write(slot.join("src/main.rs"), "fn main() { staged(); }\n").unwrap();
    run(&["add", "src/main.rs"]);
    std::fs::write(slot.join("src/main.rs"), "fn main() { staged(); and_more(); }\n").unwrap();
    std::fs::remove_file(slot.join("docs/guide.md")).unwrap();
    run(&["rm", "--quiet", "empty"]);
    run(&["mv", "src/lib/util.rs", "src/lib/renamed.rs"]);
    std::fs::write(slot.join("new.txt"), "untracked\n").unwrap();
    std::fs::create_dir_all(slot.join("fresh/dir")).unwrap();
    std::fs::write(slot.join("fresh/dir/deep.txt"), "untracked, deep\n").unwrap();
    std::fs::write(slot.join("debug.log"), "ignored file\n").unwrap();
    std::fs::create_dir_all(slot.join("target/debug")).unwrap();
    std::fs::write(slot.join("target/debug/out"), "ignored directory\n").unwrap();
    std::fs::remove_file(slot.join("link")).unwrap();
    std::os::unix::fs::symlink("docs", slot.join("link")).unwrap();
    std::fs::write(slot.join("added.txt"), "committed here\n").unwrap();
    run(&["add", "added.txt"]);
    run(&["commit", "--quiet", "--message", "local"]);
    std::fs::write(slot.join("docs/with space/a file.txt"), "spaces, edited\n").unwrap();

    let found = find_record(
        &stage.volume,
        &stage.slot_root,
        &hr_api::control::WorktreeRef::Path(slot.join("src")),
    )
    .unwrap();
    assert_eq!(found.id, worktree);
    let dest = stage.scratch.path().join("ejected");
    let index_before = std::fs::read(gitdir::index_path(&stage.volume.gitdir(worktree))).unwrap();
    eject(&stage.volume, &stage.slot_root, git, worktree, &dest).unwrap();

    // A plain checkout: its own git directory, the same commit on the
    // same branch, the same status, the same bytes.
    assert!(dest.join(".git").is_dir());
    assert_eq!(git.text(&dest, &["rev-parse", "HEAD"]), git.text(&slot, &["rev-parse", "HEAD"]));
    assert_eq!(git.text(&dest, &gitdir::SYMBOLIC_HEAD), "leaving");
    let (status, stderr) = stage.status(&slot, false);
    assert!(stderr.is_empty() && status.lines().count() >= 9, "{status}{stderr}");
    assert_eq!(stage.status(&dest, false), (status.clone(), String::new()));
    let listed =
        git.ok(&slot, &["-c", "core.fsmonitor=false", "ls-files", "-z", "--cached", "--others"]);
    let mut compared = 0;
    for path in listed.split(|byte| *byte == 0).filter(|path| !path.is_empty()) {
        let (ours, theirs) = (slot.join(path_of(path)), dest.join(path_of(path)));
        match std::fs::symlink_metadata(&ours) {
            Err(_) => assert!(theirs.symlink_metadata().is_err(), "{}", theirs.display()),
            Ok(meta) if meta.file_type().is_symlink() => {
                assert_eq!(
                    std::fs::read_link(&ours).unwrap(),
                    std::fs::read_link(&theirs).unwrap()
                );
            }
            Ok(_) => assert_eq!(std::fs::read(&ours).unwrap(), std::fs::read(&theirs).unwrap()),
        }
        compared += 1;
    }
    assert!(compared >= 14, "{compared}");
    for diff in [&["diff", "--cached"][..], &["diff"]] {
        let mut args = off.to_vec();
        args.extend_from_slice(diff);
        assert_eq!(git.ok(&dest, &args), git.ok(&slot, &args), "{diff:?}");
    }
    // The worktree it came from is as it was.
    assert_eq!(
        std::fs::read(gitdir::index_path(&stage.volume.gitdir(worktree))).unwrap(),
        index_before
    );

    // Only below a destination that does not exist; only a live
    // worktree.
    let again = eject(&stage.volume, &stage.slot_root, git, worktree, &dest).unwrap_err();
    assert_eq!(again.code(), "worktree.destination_exists");
    let parked = Record { state: WorktreeState::Parked, slot: None, ..record };
    std::fs::write(stage.volume.record(worktree), parked.encode()).unwrap();
    let refused =
        eject(&stage.volume, &stage.slot_root, git, worktree, &stage.scratch.path().join("no"));
    assert_eq!(refused.unwrap_err().code(), "worktree.wrong_state");
}
